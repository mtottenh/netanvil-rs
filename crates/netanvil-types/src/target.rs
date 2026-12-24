//! Target address syntax and resolution for the socket protocols.

use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::error::{NetAnvilError, Result};
use crate::kinds::{Protocol, TargetForm};

/// Check the syntax of a target for `protocol` without touching the network.
pub fn check_target(target: &str, protocol: Protocol) -> Result<()> {
    match protocol.facts().target_form {
        TargetForm::Url => check_url(target, protocol),
        TargetForm::Address => host_port(target, protocol).map(drop),
    }
}

/// The targets of a test: what the user wrote, and where it leads.
///
/// Generators that send to socket addresses use [`addrs`](Self::addrs).
/// Plugins get the [`names`](Self::names), the same way at the start and on
/// every update.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Targets {
    names: Vec<String>,
    addrs: Vec<SocketAddr>,
}

impl Targets {
    /// Check every target and, for the socket protocols, resolve it. Blocks
    /// on DNS. Fails on the first bad target.
    pub fn resolve(names: Vec<String>, protocol: Protocol) -> Result<Self> {
        let addrs = match protocol.facts().target_form {
            TargetForm::Url => {
                for name in &names {
                    check_target(name, protocol)?;
                }
                Vec::new()
            }
            TargetForm::Address => names
                .iter()
                .map(|t| resolve_target(t, protocol))
                .collect::<Result<_>>()?,
        };
        Ok(Self { names, addrs })
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn into_names(self) -> Vec<String> {
        self.names
    }

    /// One address per name. Empty for HTTP, where the client looks up hosts.
    pub fn addrs(&self) -> &[SocketAddr] {
        &self.addrs
    }
}

/// HTTP targets, which need no resolution. They are not checked.
impl From<Vec<String>> for Targets {
    fn from(names: Vec<String>) -> Self {
        Self {
            names,
            addrs: Vec::new(),
        }
    }
}

/// Whether new targets have an effect on the requests of a running test. Whoever
/// asks for them is told if not.
#[derive(Debug, Clone)]
pub enum TargetChanges {
    /// The generators take new targets.
    Taken,
    /// They would have no effect, for this reason.
    Refused(&'static str),
    /// They are for the requests that a plugin does not give a target.
    ForRequestsWithout(Arc<OwnTargets>),
}

impl TargetChanges {
    /// Why new targets would have no effect now, or are not known to have one.
    pub fn check(&self) -> std::result::Result<(), &'static str> {
        match self {
            Self::Taken => Ok(()),
            Self::Refused(why) => Err(why),
            Self::ForRequestsWithout(own) => own.check(),
        }
    }
}

/// Whether the requests of a plugin had targets of their own. Shared by the
/// generators of all cores.
#[derive(Debug, Default)]
pub struct OwnTargets {
    with: AtomicBool,
    without: AtomicBool,
}

impl OwnTargets {
    /// Called for every request.
    pub fn note(&self, has_own: bool) {
        let seen = if has_own { &self.with } else { &self.without };
        // Only the first write is needed, and others would slow all cores down.
        if !seen.load(Ordering::Relaxed) {
            seen.store(true, Ordering::Relaxed);
        }
    }

    fn check(&self) -> std::result::Result<(), &'static str> {
        if self.without.load(Ordering::Relaxed) {
            return Ok(());
        }
        Err(match self.with.load(Ordering::Relaxed) {
            true => {
                "new targets would have no effect: the plugin has given every request a target \
                 of its own and has no update_targets(targets)"
            }
            false => {
                "it is not known yet whether new targets have an effect: the plugin has not \
                 made a request and has no update_targets(targets); try again later"
            }
        })
    }
}

/// Resolve a `scheme://host:port` or `host:port` target. Blocks on DNS when
/// the host is a name, so this must not be called from an I/O worker's
/// request path.
///
/// A target is one address. When a name has several, the first IPv4 address
/// is used, or the first of all if there is none: the order is the system
/// resolver's, and names like `localhost` have an IPv6 address on many systems
/// although the server only listens on IPv4. Every protocol can send to either
/// family. To use a certain address of a name, or all of them, list addresses
/// as targets.
pub fn resolve_target(target: &str, protocol: Protocol) -> Result<SocketAddr> {
    let addr = host_port(target, protocol)?;
    // The configuration can be right all the same.
    let found = addr.to_socket_addrs().map_err(|e| {
        NetAnvilError::Other(format!("cannot resolve {protocol} target '{target}': {e}"))
    })?;
    choose_address(found).ok_or_else(|| invalid(target, protocol, "host name has no addresses"))
}

fn choose_address(found: impl Iterator<Item = SocketAddr>) -> Option<SocketAddr> {
    let mut first = None;
    for addr in found {
        if addr.is_ipv4() {
            return Some(addr);
        }
        first.get_or_insert(addr);
    }
    first
}

fn invalid(target: &str, protocol: Protocol, why: impl std::fmt::Display) -> NetAnvilError {
    let target = quoted(target);
    NetAnvilError::Config(format!("invalid {protocol} target{target}: {why}"))
}

/// A target for messages, in quotes and after a space: only the host, since the rest
/// can have a password or a key. Empty if it is not certain where the host is.
pub(crate) fn quoted(target: &str) -> String {
    match public_part(target) {
        Some((all, true)) => format!(" '{all}'"),
        Some((host, false)) => format!(" '{host}/...'"),
        None => String::new(),
    }
}

/// Whether there is something between the scheme and the host that may be a
/// password.
pub(crate) fn has_credentials(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = rest.split(['/', '?', '#']).next();
    if host.is_some_and(|host| host.contains('@')) {
        return true;
    }
    // Not every password is where it belongs, and `http:/me:secret@a` has one.
    match url::Url::parse(url) {
        Ok(url) => !url.username().is_empty() || url.password().is_some(),
        Err(_) => url.contains('@'),
    }
}

/// `scheme://host:port` or `host:port` of a URL or target, and whether that is
/// all of it. `None` if it is not certain where the host is. The rest of a URL can
/// be as secret as a password.
pub(crate) fn public_part(url: &str) -> Option<(&str, bool)> {
    let start = url.find("://").map_or(0, |at| at + 3);
    let (scheme, rest) = url.split_at(start);
    let scheme = scheme.trim_end_matches("://");
    let mut known = Protocol::ALL.iter().flat_map(|p| p.facts().schemes);
    let is_known = start == 0 || known.any(|s| s.name.eq_ignore_ascii_case(scheme));
    if !is_known || url.contains('@') {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (host, port) = match rest[..end].rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => (host, port),
        _ => (&rest[..end], "0"),
    };
    let is_name = |c: char| c.is_ascii_alphanumeric() || "-._".contains(c);
    let in_brackets = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
    let is_address = in_brackets
        .unwrap_or(host)
        .parse::<std::net::Ipv6Addr>()
        .is_ok();
    let is_host = !host.is_empty() && host.chars().all(is_name) || is_address;
    let is_port = port.parse::<u16>().is_ok();
    (is_host && is_port).then(|| (&url[..start + end], matches!(&rest[end..], "" | "/")))
}

/// Why there are none in a target, and where they belong.
fn no_credentials(protocol: Protocol) -> String {
    let instead = protocol.facts().credentials;
    let instead = instead.map(|instead| format!("; {instead}"));
    let instead = instead.unwrap_or_default();
    format!("credentials in a target are not used{instead}")
}

fn has_scheme(protocol: Protocol, given: &str) -> bool {
    let mut schemes = protocol.facts().schemes.iter();
    schemes.any(|scheme| scheme.name.eq_ignore_ascii_case(given))
}

/// What to add if the target would be fine in another test.
fn if_of_another(target: &str) -> &'static str {
    match Protocol::from_target(target) {
        Ok(_) => "; all targets of a test need the same protocol",
        Err(_) => "",
    }
}

/// Strip an optional `scheme://` prefix and check that `host:port` remains.
fn host_port(target: &str, protocol: Protocol) -> Result<&str> {
    let addr = match target.split_once("://") {
        Some((scheme, rest)) if has_scheme(protocol, scheme) => rest,
        Some(_) => {
            let why = format!(
                "wrong scheme, expected '{protocol}'{}",
                if_of_another(target)
            );
            return Err(invalid(target, protocol, why));
        }
        None => target,
    };
    if addr.contains('@') {
        return Err(invalid(target, protocol, no_credentials(protocol)));
    }
    let (host, port) = addr
        .rsplit_once(':')
        .ok_or_else(|| invalid(target, protocol, "expected HOST:PORT"))?;
    let bracketed = host.starts_with('[') && host.ends_with(']');
    let host_ok = if bracketed {
        host[1..host.len() - 1]
            .parse::<std::net::Ipv6Addr>()
            .is_ok()
    } else {
        !host.is_empty() && !host.contains([':', '/', '[', ']', '?', '#', ' '])
    };
    if !host_ok {
        return Err(invalid(target, protocol, "bad host"));
    }
    match port.parse::<u16>() {
        Ok(0) => Err(invalid(target, protocol, "port must not be 0")),
        Ok(_) => Ok(addr),
        Err(_) => Err(invalid(target, protocol, "bad port")),
    }
}

/// A URL is valid if the HTTP client can use it, so this parses it the same
/// way. Two things the parser accepts can only be mistakes: port 0, and a
/// missing host, for which it would take the first part of the path.
fn check_url(target: &str, protocol: Protocol) -> Result<()> {
    let bad = |why: String| Err(invalid(target, protocol, why));
    let schemes = || {
        let schemes = protocol.facts().schemes.iter();
        let schemes: Vec<_> = schemes.map(|s| format!("{}://", s.name)).collect();
        schemes.join(" or ")
    };
    let Some((_, rest)) = target.split_once("://") else {
        return bad(format!("expected a URL with {}", schemes()));
    };
    if has_credentials(target) {
        return bad(no_credentials(protocol));
    }
    let url = match url::Url::parse(target) {
        Ok(url) => url,
        Err(e) => return bad(e.to_string()),
    };
    if !has_scheme(protocol, url.scheme()) {
        let another = if_of_another(target);
        return bad(format!("expected a URL with {}{another}", schemes()));
    }
    if rest.starts_with(['/', '\\', '?', '#']) || rest.is_empty() {
        return bad("missing host".into());
    }
    if url.port() == Some(0) {
        return bad("port must not be 0".into());
    }
    Ok(())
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
    fn one_address_is_chosen_and_ipv4_preferred() {
        let choose = |addrs: &[&str]| {
            choose_address(addrs.iter().map(|a| a.parse().unwrap())).map(|a| a.to_string())
        };
        let mixed = ["[2001:db8::1]:80", "192.0.2.1:80", "192.0.2.2:80"];
        assert_eq!(choose(&mixed).unwrap(), "192.0.2.1:80");
        let v6 = ["[2001:db8::1]:80", "[2001:db8::2]:80"];
        assert_eq!(choose(&v6).unwrap(), "[2001:db8::1]:80");
        assert_eq!(choose(&[]), None);
    }

    #[test]
    fn targets_keep_the_names_next_to_the_addresses() {
        let names = vec!["udp://localhost:9".to_string(), "127.0.0.1:7".into()];
        let targets = Targets::resolve(names.clone(), Protocol::Udp).unwrap();
        assert_eq!(targets.names(), names);
        assert_eq!(targets.addrs().len(), 2);
        assert_eq!(targets.addrs()[1].to_string(), "127.0.0.1:7");
        assert!(Targets::resolve(names, Protocol::Http).is_err());
    }

    #[test]
    fn a_target_for_another_protocol_is_said_to_be_one() {
        for (target, protocol, is_known) in [
            ("tcp://a:1", Protocol::Http, true),
            ("http://a:1", Protocol::Tcp, true),
            ("redis://a:1", Protocol::Udp, true),
            ("ftp://a:1", Protocol::Http, false),
            ("ftp://a:1", Protocol::Tcp, false),
        ] {
            let error = check_target(target, protocol).unwrap_err().to_string();
            let says_so = error.contains("all targets of a test need the same protocol");
            assert_eq!(says_so, is_known, "{error}");
        }
    }

    /// A password that is not sent is no reason to print it.
    #[test]
    fn credentials_are_refused_and_not_repeated() {
        for (target, protocol, expected) in [
            ("http://me:hunter2@a/", Protocol::Http, "--header"),
            ("https://hunter2@a:1/?q=1", Protocol::Http, "--header"),
            (
                "http://me:hunt/er2@a/",
                Protocol::Http,
                "invalid http target",
            ),
            ("me:hunter2@a", Protocol::Http, "http:// or https://"),
            (
                "redis://:hunter2@a:1",
                Protocol::Redis,
                "--redis-password-file",
            ),
            (
                "redis://:hunt/er2@a:1",
                Protocol::Redis,
                "--redis-password-file",
            ),
            ("tcp://me:hunter2@a:1", Protocol::Tcp, "credentials"),
            ("udp://me:hunter2@a", Protocol::Udp, "credentials"),
        ] {
            let error = check_target(target, protocol).unwrap_err().to_string();
            assert!(error.contains(expected), "{target}: {error}");
            for part in ["hunt", "er2", "me:"] {
                assert!(!error.contains(part), "{target}: {error}");
            }
        }
        // The rest of a URL can be as secret as a password.
        for (target, shown) in [
            ("htps://a/?key=hunter2", ""),
            ("http://a:x/?key=hunter2", ""),
            ("http://a:0/?key=hunter2", " 'http://a:0/...'"),
            ("http://a b/hunter2", ""),
            ("tcp://a:1/hunter2", " 'tcp://a:1/...'"),
            ("hunter2://a:1", ""),
            ("a/hunter2:1", " 'a/...'"),
            ("a:hunter2", ""),
        ] {
            for protocol in Protocol::ALL {
                let Err(error) = check_target(target, *protocol) else {
                    panic!("{target}");
                };
                let error = error.to_string();
                assert!(!error.contains("hunter2"), "{error}");
                let expected = format!("invalid {protocol} target{shown}: ");
                assert!(error.contains(&expected), "{target}: {error}");
            }
        }
        for target in ["http://a/@me", "http://a?to=me@b", "http://a#@"] {
            check_target(target, Protocol::Http).unwrap();
        }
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
            assert!(err.contains("invalid tcp target"), "{err}");
        }
    }

    #[test]
    fn http_targets() {
        for target in [
            "http://localhost:8080",
            "https://example.com/a b?q=\u{e9}",
            "HTTP://[::1]:80/x",
            "http://b\u{fc}cher.example/",
            "http://host:/",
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
