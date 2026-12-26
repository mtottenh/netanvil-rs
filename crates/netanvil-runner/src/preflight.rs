//! Whether this machine can run a test, as far as that can be told before.
//!
//! A test is refused only if no request could be sent, whatever the target does.
//! Everything else is a warning. In particular, a limit on connections is not a
//! number of connections that will be needed, and how many ports are in use
//! depends on which side closes connections first, which is up to the target.
//!
//! [`Machine`] has the facts. This decides what they mean for a test.

use netanvil_core::timer_thread::timer_cpu_share;
use netanvil_types::{
    ConnectionPolicy, CountDistribution, HttpVersion, NetAnvilError, PlannedLoad, Protocol,
    ProtocolConfig, Result, TcpTestMode, TestConfig, UdpMatching, ValueDistribution, MORE_FILES,
};

use crate::machine::{LocalPorts, Machine, TIME_WAIT};
use crate::prepare::connection_limits;
use crate::servers::{Destinations, Server};

/// An I/O worker has its io_uring, an eventfd to be woken up with, a socket that
/// is always ready to keep io_uring from sleeping, and, if it may spin, the
/// kernel's count of how long it waited for a CPU.
const FILES_PER_WORKER: u64 = 4;

const MORE_PORTS: &str = "use more target addresses, ports or agents, or widen the range";

/// Check a configuration that has been validated. Returns warnings, or an error
/// if the test cannot send anything on this machine.
///
/// `load` is what this machine has to do. The destinations are missing if they are
/// up to a plugin. Blocks on DNS if the answer matters.
pub(crate) fn check(
    config: &TestConfig,
    workers: usize,
    load: PlannedLoad,
    destinations: Option<&Destinations>,
    machine: &Machine,
) -> Result<Vec<String>> {
    let needs = Needs {
        config,
        workers,
        load,
        destinations,
        pool: connection_limits(config),
    };
    let connections = config.protocol.connections();
    if connections.is_some_and(|c| c.tcp_fast_open) && machine.allows_fast_open() == Some(false) {
        return Err(NetAnvilError::Config(
            "this machine does not allow TCP Fast Open, so the test could not open any \
             connection. Set the lowest bit of net.ipv4.tcp_fastopen (sysctl \
             net.ipv4.tcp_fastopen=1), or turn off tcp_fast_open"
                .into(),
        ));
    }
    let mut warnings = Vec::new();
    if let Some((open, limit)) = machine.open_files() {
        warnings.extend(files(&needs, open, limit)?);
    }
    if let Some(ports) = machine.local_ports() {
        if ports.available() == 0 {
            return Err(NetAnvilError::Config(format!(
                "this machine has no local ports for connections: {ports}. Widen the range, or \
                 reserve fewer ports"
            )));
        }
        warnings.extend(match config.protocol.kind() {
            Protocol::Udp | Protocol::Dns => udp_ports(&needs, &ports),
            Protocol::Http | Protocol::Tcp | Protocol::Redis => {
                tcp_ports(&needs, &ports, machine, Destinations::servers)
            }
        });
    }
    if let Some(quota) = machine.cpu_quota() {
        // It does not apply to a thread with real-time priority, which the timer
        // thread gives itself if it can.
        if machine.allows_real_time() == Some(false) {
            warnings.extend(timer_quota(load, quota));
        }
    }
    Ok(warnings)
}

// --- What a test needs -----------------------------------------------------------

struct Needs<'a> {
    config: &'a TestConfig,
    workers: usize,
    load: PlannedLoad,
    destinations: Option<&'a Destinations>,
    /// For TCP and Redis: how many connections a worker opens to each address, and
    /// to all of them.
    pool: (usize, usize),
}

impl Needs<'_> {
    /// Requests that can be in progress at the same time, if none is answered.
    fn concurrency(&self) -> f64 {
        let timeout = self.config.request_timeout();
        let limit = self.config.max_in_flight;
        let limit = limit.resolve(None, timeout, self.workers);
        let limit = limit.map_or(f64::INFINITY, |n| n as f64 * self.workers as f64);
        limit.min(self.load.peak_rps * timeout.as_secs_f64())
    }

    /// Whether every request leaves an open connection behind. The protocols
    /// other than HTTP close it.
    fn abandons_connections(&self) -> bool {
        let http = self.config.protocol.http();
        http.is_some_and(|http| http.connections.connection_policy == ConnectionPolicy::NoReuse)
    }

    /// The most connections that the configuration explicitly allows to so many
    /// targets, which get this share of the requests. 0 if it has no limit: that
    /// is the default, and says nothing about the test.
    fn allowed_connections(&self, targets: usize, share: f64) -> f64 {
        let connections = self.config.protocol.connections();
        let limit = connections.and_then(|c| c.max_connections);
        let workers = self.workers as f64;
        let allowed = limit.unwrap_or(0) as f64 * workers;
        let allowed = match &self.config.protocol {
            ProtocolConfig::Http(http) => match http.http_version {
                // Requests share a few connections.
                HttpVersion::Http2 | HttpVersion::Http2c => 0.0,
                HttpVersion::Http1 | HttpVersion::Auto => allowed * targets as f64,
            },
            // These count by address, and stay below the limit on open files.
            ProtocolConfig::Tcp(_) | ProtocolConfig::Redis(_) => {
                allowed.min(self.pool.1 as f64 * workers)
            }
            ProtocolConfig::Udp(_) | ProtocolConfig::Dns(_) => 0.0,
        };
        allowed.min(self.concurrency() * share)
    }

    /// The same for UDP sockets. `None` if the configuration has no limit: the
    /// default is no more than the open files and local ports allow.
    fn allowed_sockets(&self) -> Option<f64> {
        let ProtocolConfig::Udp(udp) = &self.config.protocol else {
            return None;
        };
        let exclusive = udp.expect_response && udp.matching == UdpMatching::Raw;
        let limit = udp.max_sockets.filter(|_| exclusive)?;
        Some((limit as f64 * self.workers as f64).min(self.concurrency()))
    }

    /// The fraction of requests after which a connection is closed, at least.
    fn closed_per_request(&self) -> f64 {
        if let ProtocolConfig::Tcp(tcp) = &self.config.protocol {
            if tcp.mode == TcpTestMode::CRR {
                return 1.0;
            }
        }
        let Some(connections) = self.config.protocol.connections() else {
            return 0.0;
        };
        match &connections.connection_policy {
            ConnectionPolicy::KeepAlive => 0.0,
            ConnectionPolicy::NoReuse if self.abandons_connections() => 0.0,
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
}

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

// --- Whether the machine has it ---------------------------------------------------

/// The files of the engine that are open for the whole test: of each worker, and of
/// all together.
fn engine_files(config: &TestConfig) -> (u64, u64) {
    let has = |there_is: bool| u64::from(there_is);
    let per_worker = FILES_PER_WORKER + has(config.event_log.is_some());
    // The poller has a connection to the source.
    let shared = has(config.control_trace.is_some()) + has(config.external_metrics.is_some());
    (per_worker, shared)
}

/// This process may have `limit` open files and has `open` already, or needs them
/// for something else than the test.
fn files(needs: &Needs, open: u64, limit: u64) -> Result<Option<String>> {
    let workers = needs.workers as u64;
    let (per_worker, shared) = engine_files(needs.config);
    let open = open + shared;
    let engine = open + per_worker * workers;
    if engine >= limit {
        return Err(NetAnvilError::Config(format!(
            "this machine allows too few open files for {workers} workers: this process may have \
             {limit} and has or needs {open} for other things, each worker needs {per_worker}, \
             and that leaves none for a connection. {MORE_FILES}, or use fewer workers (--cores)"
        )));
    }
    let left = limit - engine;
    if left < workers {
        return Ok(Some(format!(
            "this process can only open {left} more files, so not all of the {workers} workers can \
             have a connection. The requests of the others fail. {MORE_FILES}, or use fewer \
             workers (--cores)"
        )));
    }
    let left = left as f64;
    let requests = needs.load.requests;
    if needs.abandons_connections() && requests > left {
        let will = match needs.load.is_upper_bound {
            true => "can",
            false => "will",
        };
        return Ok(Some(format!(
            "the policy no-reuse keeps the connection of every request open. There {will} be \
             {requests:.0} of them, but this process can only open {left:.0} more files. Requests \
             fail once those are used up, unless the target closes connections before. \
             {MORE_FILES}, or send fewer requests"
        )));
    }
    Ok(match needs.config.protocol.kind() {
        Protocol::Udp | Protocol::Dns => {
            let most = needs.allowed_sockets().filter(|most| *most > left);
            most.map(|most| {
                format!(
                    "the test may have {most:.0} sockets (max_sockets), but this process can only \
                     open {left:.0} more files. If the target is so slow that more are needed, \
                     requests fail. {MORE_FILES}, or lower max_sockets"
                )
            })
        }
        Protocol::Tcp | Protocol::Redis => {
            let (per_target, total) = needs.pool;
            let needed = needs.concurrency() > (total * needs.workers) as f64;
            (per_target > total && needed).then(|| {
                format!(
                    "up to {per_target} connections per worker and target are allowed \
                     (max_connections), but the limit on open files only leaves {total} \
                     per worker. If all are busy, requests wait. {MORE_FILES}"
                )
            })
        }
        Protocol::Http => {
            let targets = needs.destinations.map_or(1, Destinations::count);
            let most = needs.allowed_connections(targets, 1.0);
            (most > left).then(|| {
                format!(
                    "the test may have {most:.0} connections (max_connections), but this \
                     process can only open {left:.0} more files. If the target is so slow that \
                     more are needed, requests fail. {MORE_FILES}"
                )
            })
        }
    })
}

/// Sockets for different targets cannot share a port, unlike connections.
fn udp_ports(needs: &Needs, ports: &LocalPorts) -> Option<String> {
    let most = needs.allowed_sockets()?;
    let available = ports.available();
    (most > available as f64).then(|| {
        format!(
            "the test may have {most:.0} sockets (max_sockets), but each needs a local port of its \
             own, and this machine only has {available} ({ports}). If the target is so slow that \
             more are needed, requests fail. Widen the range, lower max_sockets, or number the \
             datagrams (--udp-matching sequenced) if the target returns the number"
        )
    })
}

/// `servers` can take a while, and is only called if the answer matters.
fn tcp_ports(
    needs: &Needs,
    ports: &LocalPorts,
    machine: &Machine,
    servers: impl FnOnce(&Destinations) -> Option<Vec<Server>>,
) -> Option<String> {
    let destinations = needs.destinations?;
    let abandoned = match needs.abandons_connections() {
        true => needs.load.requests,
        false => 0.0,
    };
    let closed = needs.load.busiest_minute * needs.closed_per_request();
    let allowed = needs.allowed_connections(destinations.count(), 1.0);
    // Most tests could do with those for a single address. Then there is no need
    // to look any up.
    if abandoned.max(closed).max(allowed) <= ports.available() as f64 {
        return None;
    }
    let servers = servers(destinations)?;
    servers.iter().find_map(|server| {
        let ports = PortsFor { server, ports };
        abandoned_connections(needs, &ports)
            .or_else(|| allowed_connections(needs, &ports))
            .or_else(|| closed_connections(needs, &ports, machine))
    })
}

/// The local ports for connections to one server.
struct PortsFor<'a> {
    server: &'a Server,
    ports: &'a LocalPorts,
}

impl PortsFor<'_> {
    fn total(&self) -> f64 {
        (self.ports.available() * self.server.addrs.len()) as f64
    }
}

impl std::fmt::Display for PortsFor<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} local ports", self.ports.available())?;
        match self.server.addrs.len() {
            1 => {}
            n => write!(f, " for each of its {n} addresses")?,
        }
        write!(f, " ({})", self.ports)
    }
}

fn abandoned_connections(needs: &Needs, ports: &PortsFor) -> Option<String> {
    let server = ports.server;
    let requests = needs.load.requests * server.share;
    (needs.abandons_connections() && requests > ports.total()).then(|| {
        format!(
            "the policy no-reuse keeps the connection of every request open. That can be \
             {requests:.0} connections to {server}, but this machine only has {ports}. Requests \
             fail once those are used up, unless the target closes connections before. Send fewer \
             requests, {MORE_PORTS}"
        )
    })
}

fn allowed_connections(needs: &Needs, ports: &PortsFor) -> Option<String> {
    let server = ports.server;
    let most = needs.allowed_connections(server.targets.len(), server.share);
    (most > ports.total()).then(|| {
        format!(
            "the test may have {most:.0} connections to {server} (max_connections), but \
             this machine only has {ports}. If the target is so slow that more are needed, \
             requests fail. Lower the limit, {MORE_PORTS}"
        )
    })
}

/// About the ports of connections that this machine has closed.
fn closed_connections(needs: &Needs, ports: &PortsFor, machine: &Machine) -> Option<String> {
    let (server, total) = (ports.server, ports.total());
    // Those of connections to other servers rest at the same time.
    if (machine.most_resting_ports()? as f64) < total / server.share {
        return None;
    }
    let rest = machine.port_rest(server.addrs[0].ip())?;
    // A shorter test does not see any of them again.
    let time = rest.min(needs.config.duration);
    let requests = needs.load.peak_rps * time.as_secs_f64();
    let requests = requests.min(needs.load.busiest_minute);
    let opened = requests * needs.closed_per_request() * server.share;
    (opened > total).then(|| {
        let opens = match needs.load.is_upper_bound {
            true => "can open",
            false => "opens",
        };
        let reuse = match rest < TIME_WAIT {
            true => "",
            false => {
                ". The kernel can also reuse ports after a second: net.ipv4.tcp_tw_reuse=1, with \
                 net.ipv4.tcp_timestamps=1"
            }
        };
        format!(
            "the test {opens} {opened:.0} connections to {server} within {time:?}, but this \
             machine only has {ports}. The side that closes a connection first cannot use its \
             port again for {rest:?} (TIME_WAIT). If that is always this machine, requests to \
             this target fail above {:.0} new connections per second. Reuse connections, lower \
             the rate, {MORE_PORTS}{reuse}",
            (total / time.as_secs_f64()).floor()
        )
    })
}

/// Only says something if the timer thread alone uses up the quota. Whether the
/// rest of the test does depends on the CPU, and shows afterwards.
fn timer_quota(load: PlannedLoad, quota: f64) -> Option<String> {
    let timer = timer_cpu_share(load.peak_rps);
    (!load.is_upper_bound && timer >= quota).then(|| {
        format!(
            "this process may use {quota:.2} CPUs (a cgroup quota), and at {:.0} requests per \
             second the timer thread alone needs {timer:.2}. The kernel will stop all threads again \
             and again, for up to a tenth of a second, and the latencies will include that. Remove \
             the quota (such as the CPU limit of a container) and reserve CPUs instead, or lower \
             the rate",
            load.peak_rps
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::fixture::{Fixture, PORTS};
    use crate::servers::Target;
    use netanvil_types::{
        ConnectionConfig, EventLogOutput, HttpProtocolConfig, MetricsSource, RateConfig,
        TcpProtocolConfig, UdpProtocolConfig,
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
            protocol: ProtocolConfig::Http(HttpProtocolConfig {
                connections: ConnectionConfig {
                    connection_policy: policy,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn check_on(machine: &Machine, config: &TestConfig, workers: usize) -> Result<Vec<String>> {
        config.validate().unwrap();
        let destinations = Destinations::of(config);
        let load = config.planned_load();
        check(config, workers, load, destinations.as_ref(), machine)
    }

    fn needs(config: &TestConfig, workers: usize, pool: (usize, usize)) -> Needs<'_> {
        Needs {
            config,
            workers,
            load: config.planned_load(),
            destinations: None,
            pool,
        }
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
    fn without_permission_for_fast_open_nothing_could_be_sent() {
        let off = Fixture::new(&[("proc/sys/net/ipv4/tcp_fastopen", "2\n")]);
        let mut config = config(FAR, ConnectionPolicy::KeepAlive, 10.0, 1);
        check_on(&off.machine(), &config, 1).unwrap();
        config.protocol.connections_mut().unwrap().tcp_fast_open = true;
        let error = check_on(&off.machine(), &config, 1).unwrap_err();
        assert!(error.to_string().contains("sysctl net.ipv4.tcp_fastopen=1"));
        check_on(&Fixture::new(&[]).machine(), &config, 1).unwrap();
    }

    #[test]
    fn a_connection_per_request_can_use_up_the_ports() {
        let new = |target, rps, secs| {
            about_ports(&config(target, ConnectionPolicy::AlwaysNew, rps, secs), 2)
        };
        // Never more than a minute's worth of them at the same time.
        let warning = new(FAR, 471.0, 3600).unwrap();
        for part in [
            "28260 connections to 192.0.2.1:80 within 60s",
            "28232 local ports",
            "above 470 new",
        ] {
            assert!(warning.contains(part), "{warning}");
        }
        assert!(new(FAR, 470.0, 3600).is_none());
        assert!(new(FAR, 2_800.0, 10).is_none());
        assert!(warning.contains("net.ipv4.tcp_tw_reuse=1"), "{warning}");
        let warning = new(FAR, 2_900.0, 10).unwrap();
        assert!(warning.contains("within 10s"), "{warning}");
        assert!(warning.contains("above 2823 new"), "{warning}");
        // Its ports can be used again after a second.
        assert!(new("http://127.0.0.1/", 28_000.0, 3600).is_none());
        let warning = new("http://127.0.0.1/", 29_000.0, 3600).unwrap();
        assert!(warning.contains("within 1s"), "{warning}");
        assert!(!warning.contains("tcp_tw_reuse"), "{warning}");
    }

    #[test]
    fn ports_only_rest_as_long_as_the_kernel_keeps_track_of_them() {
        let fixture = Fixture::new(PORTS);
        let mut config = config(FAR, ConnectionPolicy::AlwaysNew, 2_000.0, 60);
        let warnings = |config: &TestConfig, most| {
            fixture.write("proc/sys/net/ipv4/tcp_max_tw_buckets", most);
            check_on(&fixture.machine(), config, 2).unwrap().len()
        };
        assert_eq!(warnings(&config, "28231"), 0);
        assert_eq!(warnings(&config, "28232"), 1);
        // Half of them belong to the other server, so neither gets that far.
        config.targets.push(ALSO_FAR.into());
        assert_eq!(warnings(&config, "56463"), 0);
        assert_eq!(warnings(&config, "56464"), 1);
    }

    #[test]
    fn names_of_the_same_server_share_its_ports() {
        let mut config = config(FAR, ConnectionPolicy::AlwaysNew, 900.0, 60);
        // Written differently, but the same address. It could as well be a name.
        config.targets.push("http://[::ffff:192.0.2.1]/".into());
        let warning = about_ports(&config, 2).unwrap();
        let expected = "54000 connections to 192.0.2.1:80 and another target with this address";
        assert!(warning.contains(expected), "{warning}");
        // Each of them has its own limit on connections.
        config.protocol.connections_mut().unwrap().connection_policy = ConnectionPolicy::KeepAlive;
        config.protocol.connections_mut().unwrap().max_connections = Some(200);
        config.rate = RateConfig::Static { rps: 10_000.0 };
        let warning = about_ports(&config, 80).unwrap();
        assert!(warning.contains("may have 32000 connections"), "{warning}");
        config.targets.pop();
        assert!(about_ports(&config, 80).is_none());
    }

    #[test]
    fn names_are_only_looked_up_if_the_ports_could_run_out() {
        let fixture = Fixture::new(PORTS);
        let machine = fixture.machine();
        let looked_up = |policy, limit, rps| {
            let mut config = config(FAR, policy, rps, 60);
            config.protocol.connections_mut().unwrap().max_connections = limit;
            let destinations = Destinations::of(&config);
            let mut needs = needs(&config, 100, (0, 0));
            needs.destinations = destinations.as_ref();
            let asked = std::cell::Cell::new(false);
            let ports = machine.local_ports().unwrap();
            tcp_ports(&needs, &ports, &machine, |_| {
                asked.set(true);
                None
            });
            asked.get()
        };
        assert!(!looked_up(ConnectionPolicy::KeepAlive, None, 1e6));
        assert!(!looked_up(ConnectionPolicy::KeepAlive, Some(282), 1e6));
        assert!(looked_up(ConnectionPolicy::KeepAlive, Some(283), 1e6));
        for policy in [ConnectionPolicy::AlwaysNew, ConnectionPolicy::NoReuse] {
            assert!(!looked_up(policy.clone(), None, 470.0));
            assert!(looked_up(policy, None, 471.0));
        }
    }

    #[test]
    fn a_short_peak_does_not_last_a_minute() {
        let mut config = config(FAR, ConnectionPolicy::AlwaysNew, 1.0, 60);
        config.targets.push(ALSO_FAR.into());
        // 20,000 connections to each of the two.
        let step = |at, rps| (Duration::from_secs(at), rps);
        config.rate = RateConfig::Step {
            steps: vec![step(0, 2_000.0), step(20, 1.0)],
        };
        assert_eq!(about_ports(&config, 2), None);
        config.targets.pop();
        assert!(about_ports(&config, 2).is_some());
    }

    #[test]
    fn a_server_with_two_addresses_has_all_ports_twice() {
        let server = Server {
            targets: vec![Target::parse("http://example/", Protocol::Http).unwrap()],
            addrs: ["192.0.2.1:80", "192.0.2.2:80"]
                .map(|a| a.parse().unwrap())
                .into(),
            share: 1.0,
        };
        let fixture = Fixture::new(PORTS);
        let ports = fixture.machine().local_ports().unwrap();
        let about = |rps| {
            let config = config("http://example/", ConnectionPolicy::AlwaysNew, rps, 60);
            let ports = PortsFor {
                server: &server,
                ports: &ports,
            };
            closed_connections(&needs(&config, 2, (0, 0)), &ports, &fixture.machine())
        };
        assert!(about(900.0).is_none());
        let warning = about(1_000.0).unwrap();
        for part in [
            "28232 local ports for each of its 2 addresses",
            "above 941 new",
        ] {
            assert!(warning.contains(part), "{warning}");
        }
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
            tcp.protocol = ProtocolConfig::Tcp(TcpProtocolConfig {
                mode,
                request_size: ValueDistribution::Fixed(1),
                ..Default::default()
            });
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
        let destinations = Destinations::of(&config);
        let machine = fixture.machine();
        let warnings = check(&config, 2, load, destinations.as_ref(), &machine).unwrap();
        assert!(
            warnings[0].contains("the test can open 60000"),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_limit_on_connections_is_not_a_need() {
        let mut config = config(FAR, ConnectionPolicy::KeepAlive, 10_000.0, 60);
        config.protocol.connections_mut().unwrap().max_connections = Some(500);
        // It would take a server that needs three seconds for a request.
        let warning = about_ports(&config, 64).unwrap();
        assert!(warning.contains("may have 32000 connections"), "{warning}");
        assert!(about_ports(&config, 32).is_none());
        // Not even if no request was answered.
        config.timeout = Some(Duration::from_secs(2));
        assert!(about_ports(&config, 64).is_none());
        config.timeout = Some(Duration::from_secs(30));
        config.protocol.http_mut().unwrap().http_version = HttpVersion::Http2c;
        assert!(about_ports(&config, 64).is_none());
    }

    #[test]
    fn udp_sockets_for_all_targets_share_the_ports() {
        let with = |max_sockets, matching| {
            let mut config = config(
                "udp://192.0.2.1:9",
                ConnectionPolicy::KeepAlive,
                50_000.0,
                60,
            );
            config.targets.push("udp://192.0.2.2:9".into());
            config.protocol = ProtocolConfig::Udp(UdpProtocolConfig {
                max_sockets,
                matching,
                ..Default::default()
            });
            config
        };
        let about = |max_sockets| about_ports(&with(max_sockets, UdpMatching::Raw), 8);
        let warning = about(Some(4_000)).unwrap();
        assert!(warning.contains("32000 sockets"), "{warning}");
        assert_eq!(about(Some(3_000)), None);
        assert_eq!(about(None), None);

        let fixture = Fixture::new(OPEN);
        let config = with(Some(4_000), UdpMatching::Raw);
        let warnings = |files| check_on(&fixture.with_open_files(Some(files)), &config, 8).unwrap();
        assert!(warnings(40_000).is_empty());
        assert!(warnings(30_000)[0].contains("only open 29965 more files"));

        // One socket is enough for datagrams that have a number.
        let config = with(Some(4_000), UdpMatching::Sequenced);
        assert_eq!(needs(&config, 8, (0, 0)).allowed_sockets(), None);
    }

    #[test]
    fn a_pool_that_cannot_grow_makes_requests_wait() {
        let mut config = config("tcp://192.0.2.1:9", ConnectionPolicy::KeepAlive, 100.0, 60);
        config.protocol = ProtocolConfig::Tcp(TcpProtocolConfig::default());
        // 3,000 if none is answered.
        let about = |config: &TestConfig, pool| {
            let needs = needs(config, 2, pool);
            files(&needs, 3, 4_007).unwrap()
        };
        let warning = about(&config, (1_200, 1_000)).unwrap();
        for part in [
            "up to 1200 connections",
            "only leaves 1000",
            "requests wait",
        ] {
            assert!(warning.contains(part), "{warning}");
        }
        assert_eq!(about(&config, (1_000, 1_000)), None);
        // Requests that never exist do not have to wait.
        config.timeout = Some(Duration::from_secs(20));
        assert_eq!(about(&config, (1_200, 1_000)), None);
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
        // Two workers have four each, and three are open already.
        assert_eq!(warnings(30_011).len(), 1);
        let [files, _] = &warnings(30_010)[..] else {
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
        assert_eq!(refused(36, 8), None);
        let error = refused(35, 8).unwrap();
        for part in [
            "too few open files for 8 workers",
            "may have 35 and has or needs 3",
            "LimitNOFILE",
        ] {
            assert!(error.contains(part), "{error}");
        }
        assert_eq!(refused(35, 7), None);

        fixture.write("proc/sys/net/ipv4/ip_local_reserved_ports", "32768-60998");
        assert_eq!(refused(36, 8), None);
        fixture.write("proc/sys/net/ipv4/ip_local_reserved_ports", "32768-60999");
        let error = refused(36, 8).unwrap();
        assert!(error.contains("no local ports"), "{error}");
        assert!(
            error.contains("28232 of them in net.ipv4.ip_local_reserved"),
            "{error}"
        );
    }

    /// Of everything that a test has open besides connections.
    #[test]
    fn every_file_of_the_engine_counts() {
        let fixture = Fixture::new(&[PORTS, OPEN].concat());
        let plain = config(FAR, ConnectionPolicy::KeepAlive, 1.0, 10);
        let logged = TestConfig {
            event_log: Some(EventLogOutput {
                output_dir: "log".into(),
                sample_rate: 1.0,
            }),
            ..plain.clone()
        };
        let traced = TestConfig {
            control_trace: Some("trace".into()),
            ..plain.clone()
        };
        let polling = TestConfig {
            external_metrics: Some(MetricsSource {
                url: "http://192.0.2.1/".into(),
                field: "load".into(),
            }),
            ..plain.clone()
        };
        // Three are open, and there has to be one for a connection.
        for (config, reserved, needed) in [
            (&plain, 0, 3 + 2 * 4 + 1),
            (&plain, 5, 3 + 5 + 2 * 4 + 1),
            (&logged, 0, 3 + 2 * 5 + 1),
            (&traced, 0, 3 + 1 + 2 * 4 + 1),
            (&polling, 0, 3 + 1 + 2 * 4 + 1),
        ] {
            let on = |allowed| {
                let machine = fixture
                    .with_open_files(Some(allowed))
                    .reserve_files(reserved);
                let (open, limit) = machine.open_files().unwrap();
                files(&needs(config, 2, (10, 10)), open, limit)
            };
            assert!(on(needed - 1).is_err(), "{needed}");
            // One of the two workers gets none.
            let warning = on(needed).unwrap().unwrap();
            assert!(warning.contains("only open 1 more files"), "{warning}");
            assert!(warning.contains(MORE_FILES), "{warning}");
            assert_eq!(on(needed + 1).unwrap(), None, "{needed}");
        }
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
        // The rate at which it needs this much of a CPU.
        let rate_for = |share: f64| {
            let enough = |thousands: &u32| timer_cpu_share(f64::from(*thousands) * 1e3) >= share;
            f64::from((1..).find(enough).unwrap()) * 1e3
        };
        let full = rate_for(1.0);
        assert!(about(full * 0.95).is_empty());
        assert!(about(full * 1.01)[0].contains("may use 1.00 CPUs"));
        fixture.write("sys/fs/cgroup/cpu.max", "50000 100000\n");
        let half = rate_for(0.5);
        assert!(about(half * 0.95).is_empty());
        assert_eq!(about(half * 1.01).len(), 1);
        fixture.write("sys/fs/cgroup/cpu.max", "110000 100000\n");
        assert!(about(full * 5.0).is_empty());
        // Nobody knows whether an adaptive test gets that far.
        let load = PlannedLoad {
            is_upper_bound: true,
            ..config(FAR, ConnectionPolicy::KeepAlive, full, 10).planned_load()
        };
        assert_eq!(timer_quota(load, 0.5), None);
        // Threads with real-time priority have no quota.
        fixture.write("sys/fs/cgroup/cpu.max", "50000 100000\n");
        fixture.write("proc/self/status", "CapEff:\t0000000000800000\n");
        assert!(about(full * 1.01).is_empty());
    }
}
