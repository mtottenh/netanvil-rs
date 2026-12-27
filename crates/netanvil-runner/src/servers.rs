//! Where a test sends its requests, as far as that can be told before.

use std::collections::BTreeMap;
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::Duration;

use netanvil_types::kinds::TargetForm;
use netanvil_types::target::resolve_target;
use netanvil_types::{DnsMode, Protocol, TestConfig};

/// How long names may be looked up. This is only about warnings, and a leader
/// does not wait more than some seconds for an agent that has finished a test.
const LOOKUP_TIME: Duration = Duration::from_secs(2);

/// The targets of a test, with the fraction of requests that each gets.
#[derive(Debug, Clone)]
pub(crate) struct Destinations {
    targets: BTreeMap<Target, f64>,
    protocol: Protocol,
    dns_mode: Option<DnsMode>,
}

/// A host and port, as in the configuration.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Target {
    host: String,
    port: u16,
}

/// What connections lead to. Those to the same one need different local ports.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Server {
    /// All that have these addresses, such as the virtual hosts of one machine.
    pub targets: Vec<Target>,
    /// Connections go to the first one, or to the next if that fails.
    pub addrs: Vec<SocketAddr>,
    /// The fraction of requests that it gets.
    pub share: f64,
}

impl Destinations {
    /// `None` if a plugin decides about them.
    pub(crate) fn of(config: &TestConfig) -> Option<Self> {
        if config.plugin.is_some() {
            return None;
        }
        let protocol = config.protocol.kind();
        let mut targets = BTreeMap::new();
        for target in &config.targets {
            // The generators take turns.
            let share = 1.0 / config.targets.len() as f64;
            *targets.entry(Target::parse(target, protocol)?).or_default() += share;
        }
        Some(Self {
            targets,
            protocol,
            dns_mode: config
                .protocol
                .http()
                .and_then(|http| http.dns_mode.clone()),
        })
    }

    /// How many different hosts and ports there are.
    pub(crate) fn count(&self) -> usize {
        self.targets.len()
    }

    /// The servers, busiest first. Leaves out names that cannot be found, and is
    /// `None` if it takes too long to find out. Blocks on DNS.
    pub(crate) fn servers(&self) -> Option<Vec<Server>> {
        let this = self.clone();
        within(LOOKUP_TIME, move || {
            by_server(this.targets.iter().map(|(target, share)| {
                let addrs = this.addrs(target).unwrap_or_default();
                (target.clone(), *share, addrs)
            }))
        })
    }

    /// The addresses that connections can lead to, in the order in which they are
    /// tried.
    fn addrs(&self, target: &Target) -> Option<Vec<SocketAddr>> {
        let mut addrs: Vec<_> = match self.protocol.facts().target_form {
            TargetForm::Url => {
                let host = target.host.trim_matches(['[', ']']);
                (host, target.port).to_socket_addrs().ok()?.collect()
            }
            TargetForm::Address => {
                vec![resolve_target(&target.to_string(), self.protocol).ok()?]
            }
        };
        // An IPv4 address that is written as an IPv6 one is still the same.
        for addr in &mut addrs {
            addr.set_ip(addr.ip().to_canonical());
        }
        match self.dns_mode {
            Some(DnsMode::V4) => addrs.retain(SocketAddr::is_ipv4),
            Some(DnsMode::V6) => addrs.retain(SocketAddr::is_ipv6),
            Some(DnsMode::PreferV4) => addrs.sort_by_key(SocketAddr::is_ipv6),
            Some(DnsMode::PreferV6) => addrs.sort_by_key(SocketAddr::is_ipv4),
            None => {}
        }
        Some(addrs)
    }
}

/// Join the targets that have the same addresses.
fn by_server(targets: impl Iterator<Item = (Target, f64, Vec<SocketAddr>)>) -> Vec<Server> {
    let mut servers: BTreeMap<Vec<SocketAddr>, Server> = BTreeMap::new();
    for (target, share, addrs) in targets {
        if addrs.is_empty() {
            continue;
        }
        // Name servers often change the order with every answer.
        let mut any_order = addrs.clone();
        any_order.sort_unstable();
        let server = servers.entry(any_order).or_insert_with(|| Server {
            targets: Vec::new(),
            addrs,
            share: 0.0,
        });
        server.targets.push(target);
        server.share += share;
    }
    let mut servers: Vec<_> = servers.into_values().collect();
    servers.sort_by(|a, b| b.share.total_cmp(&a.share));
    servers
}

impl Target {
    pub(crate) fn parse(target: &str, protocol: Protocol) -> Option<Self> {
        match protocol.facts().target_form {
            TargetForm::Url => {
                let url = url::Url::parse(target).ok()?;
                Some(Self {
                    host: url.host_str()?.to_string(),
                    port: url.port_or_known_default()?,
                })
            }
            TargetForm::Address => {
                let address = target.split_once("://").map_or(target, |(_, rest)| rest);
                let (host, port) = address.rsplit_once(':')?;
                Some(Self {
                    host: host.to_string(),
                    port: port.parse().ok()?,
                })
            }
        }
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

impl std::fmt::Display for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.targets[0])?;
        match self.targets.len() - 1 {
            0 => Ok(()),
            1 => write!(f, " and another target with this address"),
            n => write!(f, " and {n} other targets with this address"),
        }
    }
}

/// Do something that can block, but do not wait longer than this for it. The
/// system's resolver has no limit of its own that is short enough.
fn within<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (result, done) = flume::bounded(1);
    let thread = std::thread::Builder::new().name("netanvil-lookup".into());
    let work = move || drop(result.send(work()));
    thread.spawn(work).ok()?;
    done.recv_timeout(limit).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::{PluginConfig, PluginType, ProtocolConfig};

    fn config(targets: &[&str]) -> TestConfig {
        TestConfig {
            targets: targets.iter().map(|target| target.to_string()).collect(),
            ..Default::default()
        }
    }

    /// The name, the addresses and the share of each server.
    fn servers(config: &TestConfig) -> Vec<(String, String, f64)> {
        let servers = Destinations::of(config).unwrap().servers().unwrap();
        let servers = servers.iter().map(|server| {
            let addrs: Vec<_> = server.addrs.iter().map(ToString::to_string).collect();
            (server.to_string(), addrs.join(" "), server.share)
        });
        servers.collect()
    }

    fn server(name: &str, addrs: &str, share: f64) -> (String, String, f64) {
        (name.into(), addrs.into(), share)
    }

    #[test]
    fn a_server_is_an_address_and_port() {
        // The path does not matter, and 80 is the default.
        let targets = [
            "http://192.0.2.1/",
            "http://192.0.2.2:8080/a",
            "http://192.0.2.2/a",
            "http://192.0.2.2:80/b",
        ];
        assert_eq!(
            servers(&config(&targets)),
            [
                server("192.0.2.2:80", "192.0.2.2:80", 0.5),
                server("192.0.2.1:80", "192.0.2.1:80", 0.25),
                server("192.0.2.2:8080", "192.0.2.2:8080", 0.25),
            ]
        );
    }

    #[test]
    fn different_names_can_lead_to_the_same_server() {
        // Only the way in which it is written differs. It could as well be a name.
        let mut config = config(&["http://192.0.2.1/", "http://[::ffff:192.0.2.1]/"]);
        let name = "192.0.2.1:80 and another target with this address";
        assert_eq!(servers(&config), [server(name, "192.0.2.1:80", 1.0)]);
        // It has no address of the other kind.
        config.protocol.http_mut().unwrap().dns_mode = Some(DnsMode::V6);
        assert_eq!(servers(&config), []);
        config.targets = vec!["http://[2001:db8::1]/".into()];
        assert_eq!(servers(&config).len(), 1);
        config.protocol.http_mut().unwrap().dns_mode = Some(DnsMode::V4);
        assert_eq!(servers(&config), []);
    }

    #[test]
    fn the_order_of_addresses_does_not_make_another_server() {
        let target = |url, addrs: [&str; 2]| {
            let target = Target::parse(url, Protocol::Http).unwrap();
            (target, 0.5, addrs.map(|a| a.parse().unwrap()).to_vec())
        };
        let (one, two) = ("192.0.2.1:80", "192.0.2.2:80");
        let targets = [
            target("http://a.example/", [two, one]),
            target("http://b.example/", [one, two]),
        ];
        let servers = by_server(targets.into_iter());
        assert_eq!((servers.len(), servers[0].share), (1, 1.0));
        // Connections go to the first one that the first name has.
        assert_eq!(servers[0].addrs[0].to_string(), two);
    }

    #[test]
    fn other_protocols_have_targets_without_a_url() {
        let tcp = |targets: &[&str]| TestConfig {
            protocol: ProtocolConfig::Tcp(Default::default()),
            ..config(targets)
        };
        assert_eq!(
            servers(&tcp(&["tcp://192.0.2.1:9", "[2001:db8::1]:9"])),
            [
                server("192.0.2.1:9", "192.0.2.1:9", 0.5),
                server("[2001:db8::1]:9", "[2001:db8::1]:9", 0.5),
            ]
        );
    }

    #[test]
    fn a_plugin_can_send_requests_anywhere() {
        let mut config = config(&["http://192.0.2.1/"]);
        config.plugin = Some(PluginConfig {
            plugin_type: PluginType::Lua,
            source: Vec::new(),
            limits: Default::default(),
        });
        assert!(Destinations::of(&config).is_none());
    }

    #[test]
    fn a_test_does_not_wait_long_for_names() {
        let (_never, forever) = flume::bounded::<()>(0);
        let slow = move || forever.recv().is_ok();
        assert_eq!(within(Duration::from_millis(20), slow), None);
        assert_eq!(within(Duration::from_secs(60), || 7), Some(7));
    }
}
