//! Whether this machine can run a test, as far as that can be told before.
//!
//! A test is refused only if no request could be sent, whatever the target does.
//! Everything else is a warning. In particular, a limit on connections is not a
//! number of connections that will be needed, and how many ports are in use
//! depends on which side closes connections first, which is up to the target.

use std::net::{SocketAddr, ToSocketAddrs};

use netanvil_core::timer_thread::timer_cpu_share;
use netanvil_types::target::resolve_target;
use netanvil_types::{
    ConnectionPolicy, CountDistribution, DnsMode, HttpVersion, NetAnvilError, PlannedLoad,
    Protocol, ProtocolConfig, Result, TcpTestMode, TestConfig, UdpMatching, ValueDistribution,
};

use crate::machine::{LocalPorts, Machine, TIME_WAIT};
use crate::prepare::connection_limits;

/// An I/O worker has its io_uring and an eventfd to be woken up with.
pub(crate) const FILES_PER_WORKER: u64 = 2;

const MORE_FILES: &str = "Raise the hard limit on open files: LimitNOFILE= for a systemd service, \
                          --ulimit nofile= for a container, or /etc/security/limits.conf";

/// Something that connections lead to. Each has all local ports to itself.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Destination {
    host: String,
    port: u16,
    /// The fraction of requests that go there.
    share: f64,
}

impl Destination {
    /// The addresses that connections can lead to. Blocks on DNS.
    pub(crate) fn addrs(&self, config: &TestConfig) -> Option<Vec<SocketAddr>> {
        let host = self.host.trim_matches(['[', ']']);
        if config.protocol_kind() != Protocol::Http {
            let target = format!("{}:{}", self.host, self.port);
            return Some(vec![resolve_target(&target, config.protocol_kind()).ok()?]);
        }
        let mut addrs: Vec<_> = (host, self.port).to_socket_addrs().ok()?.collect();
        match config.connections.dns_mode {
            Some(DnsMode::V4) => addrs.retain(SocketAddr::is_ipv4),
            Some(DnsMode::V6) => addrs.retain(SocketAddr::is_ipv6),
            Some(DnsMode::PreferV4 | DnsMode::PreferV6) | None => {}
        }
        (!addrs.is_empty()).then_some(addrs)
    }
}

impl std::fmt::Display for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

/// Where requests go, busiest first. `None` if that is up to a plugin.
pub(crate) fn destinations(config: &TestConfig) -> Option<Vec<Destination>> {
    if config.plugin.is_some() {
        return None;
    }
    let mut found: Vec<Destination> = Vec::new();
    // The generators take turns.
    let share = 1.0 / config.targets.len() as f64;
    for target in &config.targets {
        let (host, port) = match config.protocol_kind() {
            Protocol::Http => {
                let url = url::Url::parse(target).ok()?;
                (url.host_str()?.to_string(), url.port_or_known_default()?)
            }
            _ => {
                let address = target.split_once("://").map_or(&**target, |(_, rest)| rest);
                let (host, port) = address.rsplit_once(':')?;
                (host.to_string(), port.parse().ok()?)
            }
        };
        match found.iter_mut().find(|d| d.host == host && d.port == port) {
            Some(known) => known.share += share,
            None => found.push(Destination { host, port, share }),
        }
    }
    found.sort_by(|a, b| b.share.total_cmp(&a.share));
    Some(found)
}

/// Check a configuration that has been validated. Returns warnings, or an error
/// if the test cannot send anything on this machine.
///
/// `load` is what this node has to do. Blocks on DNS if the answer matters.
pub(crate) fn check(
    config: &TestConfig,
    workers: usize,
    load: PlannedLoad,
    machine: &Machine,
) -> Result<Vec<String>> {
    let check = Check {
        config,
        workers,
        load,
        machine,
    };
    let mut warnings = Vec::new();
    warnings.extend(check.files()?);
    warnings.extend(check.ports()?);
    warnings.extend(check.quota());
    Ok(warnings)
}

struct Check<'a> {
    config: &'a TestConfig,
    workers: usize,
    load: PlannedLoad,
    machine: &'a Machine,
}

impl Check<'_> {
    /// Requests that can be in progress at the same time, if none is answered.
    fn concurrency(&self) -> f64 {
        let connections = &self.config.connections;
        let timeout = connections.request_timeout;
        let limit = connections
            .max_in_flight_per_core
            .resolve(None, timeout, self.workers);
        let limit = limit.map_or(f64::INFINITY, |n| n as f64 * self.workers as f64);
        limit.min(self.load.peak_rps * timeout.as_secs_f64())
    }

    /// Whether requests share connections, so that there are only a few.
    fn is_http2(&self) -> bool {
        let version = self.config.http_version;
        self.config.protocol_kind() == Protocol::Http
            && matches!(version, HttpVersion::Http2 | HttpVersion::Http2c)
    }

    /// Whether every request leaves an open connection behind. The other
    /// protocols close it.
    fn abandons_connections(&self) -> bool {
        self.config.protocol_kind() == Protocol::Http
            && matches!(
                self.config.connections.connection_policy,
                ConnectionPolicy::NoReuse
            )
    }

    fn files(&self) -> Result<Option<String>> {
        let Some((open, limit)) = self.machine.open_files() else {
            return Ok(None);
        };
        let workers = self.workers as u64;
        let engine = open + FILES_PER_WORKER * workers;
        if engine >= limit {
            return Err(NetAnvilError::Config(format!(
                "this machine cannot run the test: this process may have {limit} open files. \
                 It has {open} already, {workers} workers need {FILES_PER_WORKER} each, and that \
                 leaves none for a connection. {MORE_FILES}; or use fewer workers (--cores)"
            )));
        }
        let left = (limit - engine) as f64;
        if self.abandons_connections() && self.load.requests > left {
            return Ok(Some(format!(
                "the policy no-reuse keeps the connection of every request open, and there {} \
                 {:.0} requests, but this process can only open {left:.0} more files. Requests \
                 fail once they are used up, unless the target closes connections before. \
                 {MORE_FILES}; or send fewer requests",
                match self.load.is_upper_bound {
                    true => "can be",
                    false => "will be",
                },
                self.load.requests,
            )));
        }
        let per_target = self.config.connections.max_connections_per_core;
        match self.config.protocol_kind() {
            Protocol::Udp | Protocol::Dns => {
                let most = self.udp_sockets().unwrap_or(0.0);
                Ok((most > left).then(|| {
                    format!(
                        "the test may have {most:.0} sockets (max_sockets), but this process can \
                         only open {left:.0} more files. If the target is so slow that more are \
                         needed, requests fail. {MORE_FILES}; or lower max_sockets"
                    )
                }))
            }
            Protocol::Tcp | Protocol::Redis => {
                let (per_target, total) = connection_limits(self.config);
                let needed = self.concurrency() > (total * self.workers) as f64;
                Ok((per_target > total && needed).then(|| {
                    format!(
                        "up to {per_target} connections per worker and target are allowed \
                         (max_connections_per_core), but the limit on open files only leaves \
                         {total} per worker. Further requests wait. {MORE_FILES}"
                    )
                }))
            }
            Protocol::Http => {
                let targets = destinations(self.config).map_or(1, |d| d.len());
                let allowed = per_target.unwrap_or(0) as f64 * self.workers as f64 * targets as f64;
                let most = allowed.min(self.concurrency());
                Ok((most > left && !self.is_http2()).then(|| {
                    format!(
                        "the test may have {most:.0} connections (max_connections_per_core), but \
                         this process can only open {left:.0} more files. If the target is so \
                         slow that more are needed, requests fail. {MORE_FILES}"
                    )
                }))
            }
        }
    }

    fn ports(&self) -> Result<Option<String>> {
        let Some(ports) = self.machine.local_ports() else {
            return Ok(None);
        };
        if ports.available() == 0 {
            return Err(NetAnvilError::Config(format!(
                "this machine cannot run the test: it has no local ports for connections ({ports}). \
                 Widen the range, or reserve fewer ports"
            )));
        }
        Ok(match self.config.protocol_kind() {
            Protocol::Udp | Protocol::Dns => self.udp_ports(&ports),
            Protocol::Http | Protocol::Tcp | Protocol::Redis => self.tcp_ports(&ports),
        })
    }

    /// The most sockets that the configuration allows and that can be needed.
    /// `None` if it leaves the limit to the executor, which knows this machine.
    fn udp_sockets(&self) -> Option<f64> {
        let Some(ProtocolConfig::Udp(udp)) = &self.config.protocol else {
            return None;
        };
        let exclusive = udp.expect_response && udp.matching == UdpMatching::Raw;
        let limit = udp.max_sockets.filter(|_| exclusive)?;
        let allowed = limit as f64 * self.workers as f64;
        Some(allowed.min(self.concurrency()))
    }

    /// Unlike connections, sockets for different targets cannot share a port.
    fn udp_ports(&self, ports: &LocalPorts) -> Option<String> {
        let most = self.udp_sockets()?;
        let available = ports.available();
        (most > available as f64).then(|| {
            format!(
                "the test may have {most:.0} sockets (max_sockets), but each needs a local port of \
                 its own and there are {available} ({ports}). If the target is so slow that more \
                 are needed, requests fail. Widen the range, lower max_sockets, or number the \
                 datagrams (--udp-matching sequenced) if the target returns the number"
            )
        })
    }

    fn tcp_ports(&self, ports: &LocalPorts) -> Option<String> {
        let available = ports.available() as f64;
        let warn = |destination: &Destination| {
            let requests = self.load.requests * destination.share;
            // Looking up the addresses takes time, so only if one is not enough.
            let too_many = |connections: f64| {
                let enough = connections <= available;
                !enough && {
                    let addrs = destination.addrs(self.config);
                    addrs.is_some_and(|addrs| connections > available * addrs.len() as f64)
                }
            };
            if self.abandons_connections() {
                return too_many(requests).then(|| {
                    format!(
                        "the policy no-reuse keeps the connection of every request open. That can \
                         be {requests:.0} connections to {destination}, but this machine has \
                         {available:.0} local ports for them ({ports}). Requests fail once they \
                         are used up, unless the target closes connections before. {MORE_PORTS}"
                    )
                });
            }
            let most = self.config.connections.max_connections_per_core;
            let most = most.unwrap_or(0) as f64 * self.workers as f64;
            let most = most.min(self.concurrency() * destination.share);
            let most = match self.config.protocol_kind() {
                Protocol::Http => most,
                _ => most.min((connection_limits(self.config).1 * self.workers) as f64),
            };
            if !self.is_http2() && too_many(most) {
                return Some(format!(
                    "the test may have {most:.0} connections to {destination} \
                     (max_connections_per_core), but this machine has {available:.0} local ports \
                     for them ({ports}). If the target is so slow that more are needed, requests \
                     fail. {MORE_PORTS}"
                ));
            }
            let closed = self.closed_per_request() * destination.share;
            // Even if all of them had to rest for as long as possible.
            if self.load.busiest_minute * closed <= available {
                return None;
            }
            let addrs = destination.addrs(self.config)?;
            let rest = self
                .machine
                .port_rest(addrs.first()?.ip(), ports.available())?;
            let available = available * addrs.len() as f64;
            let opened = match rest >= TIME_WAIT {
                true => self.load.busiest_minute * closed,
                false => self.load.peak_rps * closed * rest.as_secs_f64(),
            };
            (opened > available).then(|| {
                let could = match self.load.is_upper_bound {
                    true => "can open",
                    false => "opens",
                };
                format!(
                    "the test {could} {opened:.0} connections to {destination} within {rest:?}, \
                     but this machine has {available:.0} local ports for them ({ports}). The side \
                     that closes a connection first cannot use its port again for {rest:?} \
                     (TIME_WAIT). If that is always this machine, the ports run out above {:.0} \
                     new connections per second, and requests fail. Reuse connections, or lower \
                     the rate. {MORE_PORTS}, or allow ports to be reused earlier \
                     (net.ipv4.tcp_tw_reuse=1, which needs net.ipv4.tcp_timestamps=1)",
                    available / rest.as_secs_f64()
                )
            })
        };
        // The one with the most requests comes first.
        destinations(self.config)?.iter().find_map(warn)
    }

    /// The fraction of requests after which a connection is closed, at least.
    fn closed_per_request(&self) -> f64 {
        if let Some(ProtocolConfig::Tcp(tcp)) = &self.config.protocol {
            if tcp.mode == TcpTestMode::CRR {
                return 1.0;
            }
        }
        match &self.config.connections.connection_policy {
            ConnectionPolicy::KeepAlive => 0.0,
            ConnectionPolicy::AlwaysNew | ConnectionPolicy::NoReuse => 1.0,
            ConnectionPolicy::Mixed {
                persistent_ratio,
                connection_lifetime,
            } => {
                let lifetime = connection_lifetime.as_ref().and_then(mean);
                (1.0 - persistent_ratio).max(lifetime.map_or(0.0, |requests| 1.0 / requests))
            }
        }
    }

    /// The timer thread alone uses up the quota. Whether the rest of the test
    /// does so depends on the CPU, and shows afterwards.
    fn quota(&self) -> Option<String> {
        let quota = self.machine.cpu_quota()?;
        let timer = timer_cpu_share(self.load.peak_rps);
        let applies = !self.load.is_upper_bound && self.machine.allows_real_time() == Some(false);
        (applies && timer >= quota).then(|| {
            format!(
                "this process may use {quota:.2} CPUs (a cgroup quota), and at {:.0} requests per \
                 second the timer thread alone needs {timer:.2}. The kernel will stop all threads \
                 again and again, for up to a tenth of a second, and the latencies will include \
                 that. Remove the quota (such as the CPU limit of a container) and reserve CPUs \
                 instead, or lower the rate",
                self.load.peak_rps
            )
        })
    }
}

const MORE_PORTS: &str = "Use more target addresses or ports, or more agents, widen the range \
                          (net.ipv4.ip_local_port_range)";

/// Requests per connection, if that is easy to tell.
fn mean(lifetime: &CountDistribution) -> Option<f64> {
    let mean = match lifetime {
        ValueDistribution::Fixed(n) => f64::from(*n),
        ValueDistribution::Uniform { min, max } => (f64::from(*min) + f64::from(*max)) / 2.0,
        ValueDistribution::Normal { mean, .. } | ValueDistribution::Exponential { mean } => *mean,
        _ => return None,
    };
    Some(mean.max(1.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::fixture::{Fixture, PORTS};
    use netanvil_types::{
        ConnectionConfig, InFlightCap, RateConfig, TcpProtocolConfig, UdpProtocolConfig,
    };
    use std::time::Duration;

    /// Two addresses that belong to nobody.
    const FAR: &str = "http://192.0.2.1/";
    const ALSO_FAR: &str = "http://192.0.2.2/";

    fn config(target: &str, policy: ConnectionPolicy, rps: f64, secs: u64) -> TestConfig {
        TestConfig {
            targets: vec![target.into()],
            rate: RateConfig::Static { rps },
            duration: Duration::from_secs(secs),
            connections: ConnectionConfig {
                connection_policy: policy,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn check_on(machine: &Machine, config: &TestConfig, workers: usize) -> Result<Vec<String>> {
        config.validate().unwrap();
        check(config, workers, config.planned_load(), machine)
    }

    /// The warning about ports, on a machine with the defaults of the kernel.
    fn about_ports(config: &TestConfig, workers: usize) -> Option<String> {
        let mut warnings = check_on(&Fixture::new(PORTS).machine(), config, workers).unwrap();
        assert!(warnings.len() < 2, "{warnings:?}");
        warnings.pop()
    }

    const OPEN: &[(&str, &str)] = &[
        ("proc/self/fd/0", ""),
        ("proc/self/fd/1", ""),
        ("proc/self/fd/2", ""),
    ];

    #[test]
    fn a_common_test_needs_no_comment() {
        let common = [
            TestConfig::default(),
            config(FAR, ConnectionPolicy::KeepAlive, 50_000.0, 3600),
            config(FAR, ConnectionPolicy::AlwaysNew, 400.0, 3600),
            config(FAR, ConnectionPolicy::AlwaysNew, 2_000.0, 10),
            config(
                "http://127.0.0.1/",
                ConnectionPolicy::AlwaysNew,
                20_000.0,
                3600,
            ),
            config(FAR, ConnectionPolicy::NoReuse, 100.0, 10),
        ];
        let fixture = Fixture::new(&[PORTS, OPEN].concat());
        for config in common {
            let warnings = check_on(&fixture.with_open_files(Some(20_000)), &config, 2).unwrap();
            assert!(warnings.is_empty(), "{config:?} {warnings:?}");
        }
    }

    #[test]
    fn what_is_not_known_is_no_problem() {
        let nothing = Fixture::new(&[]).machine();
        let config = config(FAR, ConnectionPolicy::NoReuse, 1e6, 3600);
        assert_eq!(
            check_on(&nothing, &config, 500).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_connection_per_request_can_use_up_the_ports() {
        let new = |target, rps, secs| {
            about_ports(&config(target, ConnectionPolicy::AlwaysNew, rps, secs), 2)
        };
        // Never more than a minute's worth of them at the same time.
        let warning = new(FAR, 471.0, 3600).unwrap();
        for part in [
            "28260 connections to 192.0.2.1:80",
            "28232 local ports",
            "above 471 new",
        ] {
            assert!(warning.contains(part), "{warning}");
        }
        assert!(new(FAR, 470.0, 3600).is_none());
        assert!(new(FAR, 2_800.0, 10).is_none());
        assert!(new(FAR, 2_900.0, 10).is_some());
        // Its ports can be used again after a second.
        assert!(new("http://127.0.0.1/", 28_000.0, 3600).is_none());
        assert!(new("http://127.0.0.1/", 29_000.0, 3600).is_some());
    }

    #[test]
    fn every_address_and_port_of_a_target_has_all_local_ports() {
        let mut config = config(FAR, ConnectionPolicy::AlwaysNew, 900.0, 60);
        let mut about = |targets: &[&str]| {
            config.targets = targets.iter().map(|t| t.to_string()).collect();
            about_ports(&config, 2)
        };
        assert!(about(&[FAR, ALSO_FAR]).is_none());
        assert!(about(&[FAR, "http://192.0.2.1:8080/"]).is_none());
        // These are the same, and so are the last two.
        assert!(about(&[FAR, "http://192.0.2.1:80/other"]).is_some());
        let warning = about(&[ALSO_FAR, FAR, "http://192.0.2.1/other"]).unwrap();
        assert!(
            warning.contains("36000 connections to 192.0.2.1:80"),
            "{warning}"
        );
    }

    #[test]
    fn only_connections_that_are_closed_leave_ports_behind() {
        let mixed = |persistent_ratio, lifetime: Option<u32>| ConnectionPolicy::Mixed {
            persistent_ratio,
            connection_lifetime: lifetime.map(ValueDistribution::Fixed),
        };
        let about = |policy| about_ports(&config(FAR, policy, 4_000.0, 60), 2);
        assert!(about(ConnectionPolicy::KeepAlive).is_none());
        assert!(about(mixed(0.9, None)).is_none());
        assert!(about(mixed(0.8, None)).is_some());
        assert!(about(mixed(1.0, Some(10))).is_none());
        assert!(about(mixed(1.0, Some(8))).is_some());

        let mut tcp = config(
            "tcp://192.0.2.1:9",
            ConnectionPolicy::KeepAlive,
            4_000.0,
            60,
        );
        let mut mode = |mode| {
            tcp.protocol = Some(ProtocolConfig::Tcp(TcpProtocolConfig {
                mode,
                payload: b"x".to_vec(),
                ..Default::default()
            }));
            check_on(&Fixture::new(PORTS).machine(), &tcp, 2).unwrap()
        };
        assert!(mode(TcpTestMode::RR).is_empty());
        assert_eq!(mode(TcpTestMode::CRR).len(), 1);
    }

    #[test]
    fn an_adaptive_test_may_need_more_than_there_is() {
        let config = config(FAR, ConnectionPolicy::AlwaysNew, 1_000.0, 60);
        let load = PlannedLoad {
            is_upper_bound: true,
            ..config.planned_load()
        };
        let fixture = Fixture::new(PORTS);
        let warnings = check(&config, 2, load, &fixture.machine()).unwrap();
        assert!(
            warnings[0].contains("the test can open 60000"),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_limit_on_connections_is_not_a_need() {
        let mut config = config(FAR, ConnectionPolicy::KeepAlive, 10_000.0, 60);
        config.connections.max_connections_per_core = Some(500);
        // It would take a server that needs three seconds for a request.
        let warning = about_ports(&config, 64).unwrap();
        assert!(warning.contains("may have 32000 connections"), "{warning}");
        assert!(about_ports(&config, 32).is_none());
        // Not even if no request was answered.
        config.connections.request_timeout = Duration::from_secs(2);
        assert!(about_ports(&config, 64).is_none());
        config.connections.request_timeout = Duration::from_secs(30);
        config.http_version = HttpVersion::Http2c;
        assert!(about_ports(&config, 64).is_none());
    }

    #[test]
    fn udp_sockets_for_all_targets_share_the_ports() {
        let mut config = config(
            "udp://192.0.2.1:9",
            ConnectionPolicy::KeepAlive,
            50_000.0,
            60,
        );
        config.targets.push("udp://192.0.2.2:9".into());
        let mut about = |max_sockets, matching| {
            config.protocol = Some(ProtocolConfig::Udp(UdpProtocolConfig {
                max_sockets,
                matching,
                ..Default::default()
            }));
            about_ports(&config, 8)
        };
        let warning = about(Some(4_000), UdpMatching::Raw).unwrap();
        assert!(warning.contains("32000 sockets"), "{warning}");
        assert!(about(Some(3_000), UdpMatching::Raw).is_none());
        assert!(about(Some(4_000), UdpMatching::Sequenced).is_none());
        assert!(about(None, UdpMatching::Raw).is_none());
        about(Some(4_000), UdpMatching::Raw);

        let fixture = Fixture::new(OPEN);
        let warnings = |files| check_on(&fixture.with_open_files(Some(files)), &config, 8).unwrap();
        assert!(warnings(40_000).is_empty());
        assert!(warnings(30_000)[0].contains("only open 29981 more files"));
    }

    #[test]
    fn tcp_connections_are_limited_by_the_open_files_of_this_process() {
        let mut config = config("tcp://192.0.2.1:9", ConnectionPolicy::KeepAlive, 1e9, 60);
        config.protocol = Some(ProtocolConfig::Tcp(TcpProtocolConfig {
            payload: b"x".to_vec(),
            ..Default::default()
        }));
        config.num_cores = 2;
        config.connections.max_in_flight_per_core = InFlightCap::Unlimited;
        config.connections.max_connections_per_core = Some(usize::MAX);
        let fixture = Fixture::new(OPEN);
        let machine = fixture.with_open_files(Some(100_000));
        let warnings = check_on(&machine, &config, 2).unwrap();
        assert!(
            warnings[0].contains("Further requests wait"),
            "{warnings:?}"
        );
        // Requests that never exist do not have to wait.
        config.rate = RateConfig::Static { rps: 1.0 };
        assert!(check_on(&machine, &config, 2).unwrap().is_empty());
    }

    #[test]
    fn abandoned_connections_keep_their_ports_and_files() {
        let fixture = Fixture::new(&[PORTS, OPEN].concat());
        let config = config(FAR, ConnectionPolicy::NoReuse, 500.0, 60);
        let warnings = |files| check_on(&fixture.with_open_files(Some(files)), &config, 2).unwrap();
        let [ports] = &warnings(100_000)[..] else {
            panic!()
        };
        assert!(
            ports.contains("30000 connections to 192.0.2.1:80"),
            "{ports}"
        );
        // Two workers have two each, and three are open already.
        assert_eq!(warnings(30_007).len(), 1);
        let [files, _] = &warnings(30_006)[..] else {
            panic!()
        };
        assert!(files.contains("only open 29999 more files"), "{files}");
    }

    #[test]
    fn a_test_is_refused_only_if_it_could_not_send_anything() {
        let fixture = Fixture::new(&[PORTS, OPEN].concat());
        let config = config(FAR, ConnectionPolicy::KeepAlive, 1.0, 10);
        let refused = |files, workers| {
            let result = check_on(&fixture.with_open_files(Some(files)), &config, workers);
            result.err().map(|e| e.to_string())
        };
        assert_eq!(refused(20, 8), None);
        let error = refused(19, 8).unwrap();
        for part in [
            "may have 19 open files",
            "3 already",
            "8 workers",
            "LimitNOFILE",
        ] {
            assert!(error.contains(part), "{error}");
        }
        assert_eq!(refused(19, 7), None);

        fixture.write("proc/sys/net/ipv4/ip_local_reserved_ports", "32768-60998");
        assert_eq!(refused(20, 8), None);
        fixture.write("proc/sys/net/ipv4/ip_local_reserved_ports", "32768-60999");
        let error = refused(20, 8).unwrap();
        assert!(error.contains("no local ports"), "{error}");
        assert!(
            error.contains("28232 of them in net.ipv4.ip_local_reserved"),
            "{error}"
        );
    }

    #[test]
    fn a_quota_matters_if_the_timer_thread_alone_uses_it_up() {
        let fixture = Fixture::new(&[
            ("proc/self/cgroup", "0::/\n"),
            ("sys/fs/cgroup/cpu.max", "100000 100000\n"),
            ("proc/self/status", "CapEff:\t0000000000000000\n"),
            (
                "proc/self/limits",
                "Max realtime priority     0          0\n",
            ),
        ]);
        let about = |rps| {
            let config = config(FAR, ConnectionPolicy::KeepAlive, rps, 10);
            check_on(&fixture.machine(), &config, 2).unwrap()
        };
        // It sleeps for most of the time between two requests.
        assert!(about(19_000.0).is_empty());
        assert!(about(20_000.0)[0].contains("may use 1.00 CPUs"));
        fixture.write("sys/fs/cgroup/cpu.max", "50000 100000\n");
        assert!(about(9_000.0).is_empty());
        assert_eq!(about(10_000.0).len(), 1);
        fixture.write("sys/fs/cgroup/cpu.max", "110000 100000\n");
        assert!(about(100_000.0).is_empty());
        // Threads with real-time priority have no quota.
        fixture.write("sys/fs/cgroup/cpu.max", "50000 100000\n");
        fixture.write("proc/self/status", "CapEff:\t0000000000800000\n");
        assert!(about(20_000.0).is_empty());
    }
}
