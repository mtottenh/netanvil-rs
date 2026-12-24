//! Where a server is.

use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;

use rcgen::SanType;
use rustls::pki_types::{DnsName, ServerName};

/// A host name or an IP address by which clients reach a server. There is no
/// port, because a certificate is for all of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address(Host);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Host {
    /// In lower case. It can begin with `*.`, for all names with one more part.
    Name(String),
    Ip(IpAddr),
}

const HERE: &str = "localhost";

impl Address {
    /// This machine, by all of its usual addresses.
    pub fn this_machine() -> Vec<Self> {
        [HERE, "127.0.0.1", "::1"]
            .map(|address| Self::from_str(address).expect("an address"))
            .into()
    }

    /// Whether only this machine can be meant.
    pub fn is_this_machine(&self) -> bool {
        match &self.0 {
            Host::Name(name) => {
                let above = name.strip_suffix(HERE);
                above.is_some_and(|above| above.is_empty() || above.ends_with('.'))
            }
            Host::Ip(ip) => ip.is_loopback(),
        }
    }

    /// Whether a service listens on all addresses of its machine by this one. Nobody
    /// can reach another machine by it.
    pub(crate) fn is_only_for_listening(&self) -> bool {
        matches!(&self.0, Host::Ip(ip) if ip.to_canonical().is_unspecified())
    }

    /// A name that is written like an address is not the same as the address,
    /// and no client would accept it.
    pub(crate) fn from_name(name: &str) -> Result<Self, String> {
        let (any, base) = match name.strip_prefix("*.") {
            Some(base) => ("*.", base),
            None => ("", name),
        };
        let base = DnsName::try_from(base).map_err(|_| not_an_address(name))?;
        let base = base.as_ref().to_ascii_lowercase();
        if !any.is_empty() && !base.contains('.') {
            return Err(format!(
                "{name:?} would be for too much: clients only accept '*.' before a name with a dot"
            ));
        }
        let name = format!("{any}{base}");
        // There may be no room for one more part.
        ServerName::try_from(looked_for(&name)).map_err(|_| not_an_address(&name))?;
        Ok(Self(Host::Name(name)))
    }

    pub(crate) fn from_ip(bytes: &[u8]) -> Result<Self, String> {
        let ip = <[u8; 4]>::try_from(bytes).map(IpAddr::from);
        let ip = ip.or_else(|_| <[u8; 16]>::try_from(bytes).map(IpAddr::from));
        ip.map(|ip| Self(Host::Ip(ip)))
            .map_err(|_| format!("an IP address of {} bytes", bytes.len()))
    }

    pub(crate) fn san(&self) -> SanType {
        match &self.0 {
            Host::Name(name) => SanType::DnsName(name.as_str().try_into().expect("plain ASCII")),
            Host::Ip(ip) => SanType::IpAddress(*ip),
        }
    }

    /// What a client would look for in the certificate.
    pub(crate) fn as_server_name(&self) -> ServerName<'static> {
        match &self.0 {
            Host::Name(name) => {
                ServerName::try_from(looked_for(name)).expect("checked when it was made")
            }
            Host::Ip(ip) => ServerName::from(*ip),
        }
    }
}

impl FromStr for Address {
    type Err = String;

    fn from_str(address: &str) -> Result<Self, String> {
        match address.parse() {
            Ok(ip) => Ok(Self(Host::Ip(ip))),
            Err(_) => Self::from_name(address),
        }
    }
}

/// A name that a client looks for if this one is in a certificate. A `*` stands for
/// many of them.
fn looked_for(name: &str) -> String {
    name.replacen('*', "any", 1)
}

fn not_an_address(given: &str) -> String {
    let start: String = given.chars().take(100).collect();
    let hint = match given.is_ascii() {
        true => "",
        // That is what clients look for.
        false => ". Write a name with other letters in its form for DNS, which begins with xn--",
    };
    format!("{start:?} is neither a host name nor an IP address (without a port){hint}")
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Host::Name(name) => f.write_str(name),
            Host::Ip(ip) => ip.fmt(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_addresses_are_written_in_one_way() {
        for (given, shown) in [
            ("agent.example", "agent.example"),
            ("Agent.Example", "agent.example"),
            ("agent.example.", "agent.example"),
            ("node1", "node1"),
            ("agent_1", "agent_1"),
            ("*.agents.example", "*.agents.example"),
            ("*.Agents.Example.", "*.agents.example"),
            ("10.0.0.2", "10.0.0.2"),
            ("2001:DB8::1", "2001:db8::1"),
        ] {
            let address: Address = given.parse().unwrap();
            assert_eq!(address.to_string(), shown);
        }
    }

    #[test]
    fn anything_else_is_refused() {
        let long = "a.".repeat(200);
        for bad in [
            "",
            "agent:9090",
            "agent.example:9090",
            "10.0.0.2:9090",
            "[2001:db8::1]",
            "[2001:db8::1]:9090",
            "https://agent.example",
            "agent.example/",
            "ann@agent.example",
            "999.1.1.1",
            "10.0.0",
            "10.0.0.0/8",
            "*",
            "*.",
            "*.example",
            "*.*.example.com",
            "a*.example.com",
            "agent.*.example",
            "a,DNS:b",
            "a b",
            "a\nb",
            ".example",
            "a..example",
            "-a.example",
            "münchen.example",
            &long,
        ] {
            let error = bad.parse::<Address>().unwrap_err();
            assert!(!error.contains('\n') && error.len() < 300, "{error}");
            assert_eq!(error.contains("xn--"), !bad.is_ascii(), "{error}");
        }
        let name = "xn--mnchen-3ya.example";
        assert_eq!(name.parse::<Address>().unwrap().to_string(), name);
    }

    /// A name has 253 characters at most.
    #[test]
    fn a_star_needs_room_for_a_name() {
        let base = |end| format!("{}{end}", "a.".repeat(121));
        let longest: Address = format!("*.{}", base("example")).parse().unwrap();
        assert_eq!(longest.as_server_name().to_str().len(), 253);
        assert!(format!("*.{}", base("examples"))
            .parse::<Address>()
            .is_err());
        assert!(base("examples").parse::<Address>().is_ok());
    }

    #[test]
    fn in_a_certificate_a_name_and_an_address_are_different() {
        assert!(Address::from_name("10.0.0.2").is_err());
        assert!(Address::from_name("2001:db8::1").is_err());
        let ip = Address::from_ip(&[10, 0, 0, 2]).unwrap();
        assert_eq!(ip, "10.0.0.2".parse().unwrap());
        for length in [0, 3, 5, 8, 15, 17, 32] {
            assert!(Address::from_ip(&vec![1; length]).is_err());
        }
    }

    #[test]
    fn this_machine_has_its_own_addresses() {
        for here in Address::this_machine() {
            assert!(here.is_this_machine(), "{here}");
        }
        for (address, here) in [
            ("a.localhost", true),
            ("*.a.localhost", true),
            ("127.1.2.3", true),
            ("notlocalhost", false),
            ("localhost.example", false),
            ("128.0.0.1", false),
            ("0.0.0.0", false),
            ("::2", false),
        ] {
            let address: Address = address.parse().unwrap();
            assert_eq!(address.is_this_machine(), here, "{address}");
        }
    }
}
