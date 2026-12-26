//! What the kernel says about the machine that a test runs on.
//!
//! Everything is read from files below a root directory, so that tests can use
//! one of their own. The answer is `None` if a file is missing or cannot be
//! understood. That means "unknown", never "no limit".

use std::cell::LazyCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::RangeInclusive;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

/// How long the kernel keeps the port of a connection that this side closed
/// first. Not configurable.
pub(crate) const TIME_WAIT: Duration = Duration::from_secs(60);

/// The files that describe a machine.
#[derive(Debug, Clone)]
pub struct Machine {
    root: PathBuf,
    /// How many files this process may open.
    open_file_limit: Option<u64>,
    /// How many it is going to open that a test does not know of.
    reserved_files: u64,
}

/// The ports that the kernel assigns to sockets that do not ask for one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalPorts {
    range: RangeInclusive<u16>,
    reserved: usize,
}

impl LocalPorts {
    pub(crate) fn available(&self) -> usize {
        self.range.clone().count() - self.reserved
    }
}

impl std::fmt::Display for LocalPorts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (first, last) = (self.range.start(), self.range.end());
        write!(f, "net.ipv4.ip_local_port_range is {first}-{last}")?;
        if self.reserved > 0 {
            write!(
                f,
                ", {} of them in net.ipv4.ip_local_reserved_ports",
                self.reserved
            )?;
        }
        Ok(())
    }
}

/// Whether this error means that the process has as many open files as it may.
fn has_no_file_left(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EMFILE)
}

/// The same for what people get to see. That of the engine is not an
/// [`io::Error`], but has the text of one.
pub fn is_out_of_files(error: &(dyn std::error::Error + 'static)) -> bool {
    let code = format!("(os error {})", libc::EMFILE);
    error.to_string().contains(&code)
}

/// How often a cgroup used up its CPU quota. Running totals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Throttling {
    pub periods: u64,
    /// Periods in which its threads had to wait for the next one.
    pub throttled: u64,
}

/// A network device with hardware behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Nic {
    pub name: String,
    pub receive_queues: usize,
    /// The kernel spreads the work of a queue over several CPUs (RPS).
    pub spreads_in_software: bool,
    /// The number of its NUMA domain, which Linux calls a node. Firmware does not
    /// always say.
    pub numa_domain: Option<usize>,
    pub interrupts: Vec<u32>,
}

impl Machine {
    /// The machine that this process runs on.
    pub fn this() -> Self {
        Self::at("/", netanvil_net::descriptor_limit())
    }

    /// The machine that the files below `root` describe. A process there may
    /// open `open_file_limit` files, if that is known.
    pub fn at(root: impl Into<PathBuf>, open_file_limit: Option<u64>) -> Self {
        Self {
            root: root.into(),
            open_file_limit,
            reserved_files: 0,
        }
    }

    fn read(&self, path: impl AsRef<Path>) -> Option<String> {
        fs::read_to_string(self.root.join(path)).ok()
    }

    fn number<T: FromStr>(&self, path: impl AsRef<Path>) -> Option<T> {
        self.read(path)?.trim().parse().ok()
    }

    /// Leave this many files for whatever the process starts after a test was
    /// prepared.
    pub fn reserve_files(mut self, files: u64) -> Self {
        self.reserved_files += files;
        self
    }

    /// Files that this process has open for good or are reserved, and how many it
    /// may have. If it cannot even open one more to find out, it has as many as it
    /// may.
    pub(crate) fn open_files(&self) -> Option<(u64, u64)> {
        let limit = self.open_file_limit?;
        let open = match fs::read_dir(self.root.join("proc/self/fd")) {
            Ok(open) => open.flatten(),
            Err(e) if has_no_file_left(&e) => return Some((limit, limit)),
            Err(_) => return None,
        };
        let lasting = LazyCell::new(|| self.lasting_sockets());
        let stays_open = open.filter(|entry| {
            // The limit is one for their numbers. A file that was opened before the
            // limit was lowered can have a higher number, and is not in the way.
            let number = entry.file_name().to_string_lossy().parse::<u64>();
            let file = fs::read_link(entry.path()).unwrap_or_default();
            let file = file.to_string_lossy();
            // A connection to an agent may be closed by the time it matters,
            // and the directory being read here certainly is.
            let stays = match file.strip_prefix("socket:[") {
                Some(inode) => {
                    let inode = inode.trim_end_matches(']');
                    lasting.as_ref().is_none_or(|all| all.contains(inode))
                }
                None => !file.starts_with("/proc"),
            };
            number.is_ok_and(|number| number < limit) && stays
        });
        Some((stays_open.count() as u64 + self.reserved_files, limit))
    }

    /// The inodes of sockets that stay open: those that wait for connections, and
    /// Unix sockets, as the runtime of an agent has some to be told of signals.
    /// `None` if this process cannot open one more file to find out.
    fn lasting_sockets(&self) -> Option<HashSet<String>> {
        let mut inodes = HashSet::new();
        // The kernel lists the sockets that listen before all others, and only
        // produces as much of a table as is read. Stopping there costs nothing
        // for the connections, of which there can be any number.
        for table in ["proc/net/tcp", "proc/net/tcp6"] {
            let file = match fs::File::open(self.root.join(table)) {
                Ok(file) => file,
                Err(e) if has_no_file_left(&e) => return None,
                Err(_) => continue,
            };
            for line in BufReader::new(file).lines().skip(1) {
                let Ok(line) = line else { break };
                let fields: Vec<_> = line.split_whitespace().collect();
                if fields.get(3) != Some(&"0A") {
                    break;
                }
                inodes.extend(fields.get(9).map(|inode| inode.to_string()));
            }
        }
        let unix = self.read("proc/net/unix").unwrap_or_default();
        let unix = unix.lines().skip(1);
        inodes.extend(unix.filter_map(|line| line.split_whitespace().nth(6).map(String::from)));
        Some(inodes)
    }

    // --- Ports ---------------------------------------------------------------

    pub(crate) fn local_ports(&self) -> Option<LocalPorts> {
        let sysctl = Path::new("proc/sys/net/ipv4");
        let range = self.read(sysctl.join("ip_local_port_range"))?;
        let mut ends = range.split_whitespace().map(str::parse);
        let (Some(Ok(first)), Some(Ok(last))) = (ends.next(), ends.next()) else {
            return None;
        };
        let range: RangeInclusive<u16> = first..=last;
        if range.is_empty() {
            return None;
        }
        // Without this, there are at most as many as in the range.
        let reserved = self.read(sysctl.join("ip_local_reserved_ports"));
        let reserved = reserved.and_then(|list| parse_list(&list));
        let reserved = reserved.unwrap_or_default();
        let reserved = range.clone().filter(|&port| {
            let port = usize::from(port);
            reserved.iter().any(|ports| ports.contains(&port))
        });
        Some(LocalPorts {
            reserved: reserved.count(),
            range,
        })
    }

    /// How many ports can rest at the same time, for all targets together. The
    /// kernel lets further ones be used again at once.
    pub(crate) fn most_resting_ports(&self) -> Option<usize> {
        self.number("proc/sys/net/ipv4/tcp_max_tw_buckets")
    }

    /// How long a port cannot be used for another connection to `target` once
    /// this side has closed one.
    pub(crate) fn port_rest(&self, target: IpAddr) -> Option<Duration> {
        let sysctl = Path::new("proc/sys/net/ipv4");
        let reuse = match self.number(sysctl.join("tcp_tw_reuse"))? {
            0 => false,
            1 => true,
            2 => target.to_canonical().is_loopback(),
            _ => return None,
        };
        // The timestamps tell the packets of two connections apart.
        if reuse && self.number::<u8>(sysctl.join("tcp_timestamps"))? != 0 {
            let millis = self.number(sysctl.join("tcp_tw_reuse_delay"));
            // Older kernels have no setting for it.
            return Some(Duration::from_millis(millis.unwrap_or(1000)));
        }
        Some(TIME_WAIT)
    }

    /// Whether connections may be opened with TCP Fast Open.
    pub(crate) fn allows_fast_open(&self) -> Option<bool> {
        let bits: u32 = self.number("proc/sys/net/ipv4/tcp_fastopen")?;
        Some(bits & 1 != 0)
    }

    // --- CPU quota -----------------------------------------------------------

    /// The control groups that this process belongs to and that can have a CPU
    /// quota. One applies to everything below it, so this includes the parents.
    fn cpu_groups(&self) -> Vec<PathBuf> {
        let mut groups = Vec::new();
        for line in self.read("proc/self/cgroup").unwrap_or_default().lines() {
            let mut fields = line.splitn(3, ':').skip(1);
            let (Some(controllers), Some(path)) = (fields.next(), fields.next()) else {
                continue;
            };
            let mounts = Path::new("sys/fs/cgroup");
            let mount = match controllers {
                "" => mounts.to_path_buf(),
                v1 if v1.split(',').any(|c| c == "cpu") => {
                    let own = mounts.join(v1);
                    match self.root.join(&own).is_dir() {
                        true => own,
                        false => mounts.join("cpu"),
                    }
                }
                _ => continue,
            };
            // In a container, the path can be the one outside of it. The group
            // is then the root of the mount.
            let parts = Path::new(path).components();
            let below = parts.filter(|part| matches!(part, Component::Normal(_)));
            let below: PathBuf = below.collect();
            groups.extend(below.ancestors().map(|group| mount.join(group)));
        }
        groups
    }

    fn quota_of(&self, group: &Path) -> Option<f64> {
        let (quota, period) = match self.read(group.join("cpu.max")) {
            Some(limits) => {
                let (quota, period) = limits.trim().split_once(' ')?;
                // Without a quota, it says "max".
                (quota.parse::<u64>().ok()?, period.parse::<u64>().ok()?)
            }
            None => (
                // Without a quota, it says -1.
                self.number(group.join("cpu.cfs_quota_us"))?,
                self.number(group.join("cpu.cfs_period_us"))?,
            ),
        };
        (quota > 0 && period > 0).then(|| quota as f64 / period as f64)
    }

    /// How many CPUs' worth of time this process may use, if that is limited.
    pub(crate) fn cpu_quota(&self) -> Option<f64> {
        let groups = self.cpu_groups();
        let quotas = groups.iter().filter_map(|group| self.quota_of(group));
        quotas.min_by(f64::total_cmp)
    }

    /// What came of each quota so far.
    pub(crate) fn throttling(&self) -> HashMap<PathBuf, Throttling> {
        let mut groups = self.cpu_groups();
        groups.retain(|group| self.quota_of(group).is_some());
        let stats = groups.into_iter().filter_map(|group| {
            let stat = self.read(group.join("cpu.stat"))?;
            let value = |name: &str| {
                let mut lines = stat.lines().filter_map(|line| line.split_once(' '));
                lines.find(|(key, _)| *key == name)?.1.trim().parse().ok()
            };
            let throttling = Throttling {
                periods: value("nr_periods")?,
                throttled: value("nr_throttled")?,
            };
            Some((group, throttling))
        });
        stats.collect()
    }

    /// How often this process was stopped so far because it had used up the CPU time
    /// that it may use. `None` if that is not limited, or not known.
    pub fn quota_used_up(&self) -> Option<u64> {
        let throttling = self.throttling();
        let counts = throttling.values().map(|quota| quota.throttled);
        (!throttling.is_empty()).then(|| counts.sum())
    }

    /// Whether this process can give a thread real-time priority. A CPU quota
    /// does not apply to such a thread.
    pub(crate) fn allows_real_time(&self) -> Option<bool> {
        const CAP_SYS_NICE: u32 = 23;
        let status = self.read("proc/self/status")?;
        let effective = status.lines().find_map(|l| l.strip_prefix("CapEff:"))?;
        let effective = u64::from_str_radix(effective.trim(), 16).ok()?;
        let limits = self.read("proc/self/limits")?;
        let priority = limits
            .lines()
            .find_map(|l| l.strip_prefix("Max realtime priority"))?;
        let priority = priority.split_whitespace().next()?;
        Some(effective & (1 << CAP_SYS_NICE) != 0 || priority != "0")
    }

    // --- Network devices -----------------------------------------------------

    /// The hardware that packets from `target` arrive on. `None` also if there
    /// is none, as for a target on this machine.
    pub(crate) fn nic_towards(&self, target: IpAddr) -> Option<Nic> {
        let target = target.to_canonical();
        let name = match target {
            _ if target.is_loopback() => return None,
            IpAddr::V4(ip) if !self.is_own_v4(ip)? => self.route_v4(ip)?,
            IpAddr::V4(_) => return None,
            // Own addresses have a route to the device "lo".
            IpAddr::V6(ip) => self.route_v6(ip)?,
        };
        let device = Path::new("sys/class/net").join(&name);
        // Virtual devices, such as those of containers, have no such link.
        let hardware = device.join("device");
        if !self.root.join(&hardware).is_dir() {
            return None;
        }
        // For devices of the kind virtio, that is one level above.
        let bus = match self.root.join(&hardware).join("msi_irqs").is_dir() {
            true => hardware,
            false => hardware.join(".."),
        };
        let queues = fs::read_dir(self.root.join(device.join("queues"))).ok()?;
        let queues = queues.flatten().map(|entry| entry.file_name());
        let queues = queues.filter_map(|name| name.into_string().ok());
        let queues: Vec<_> = queues.filter(|name| name.starts_with("rx-")).collect();
        let interrupts = fs::read_dir(self.root.join(bus.join("msi_irqs")));
        let interrupts = interrupts.into_iter().flatten().flatten();
        let interrupts = interrupts.filter_map(|irq| irq.file_name().to_str()?.parse().ok());
        Some(Nic {
            receive_queues: queues.len(),
            spreads_in_software: queues.iter().any(|queue| {
                let cpus = self.read(device.join("queues").join(queue).join("rps_cpus"));
                cpus.is_some_and(|mask| {
                    mask.contains(|c: char| c != ',' && c.is_alphanumeric() && c != '0')
                })
            }),
            // -1 if it is not known.
            numa_domain: self.number(bus.join("numa_node")),
            interrupts: interrupts.collect(),
            name,
        })
    }

    fn is_own_v4(&self, ip: Ipv4Addr) -> Option<bool> {
        let trie = self.read("proc/net/fib_trie")?;
        let mut address = None;
        Some(trie.lines().any(|line| {
            let line = line.trim_start();
            if let Some(leaf) = line.strip_prefix("|-- ") {
                address = leaf.trim().parse::<Ipv4Addr>().ok();
            }
            line.starts_with("/32 host LOCAL") && address == Some(ip)
        }))
    }

    fn route_v4(&self, target: Ipv4Addr) -> Option<String> {
        let routes = self.read("proc/net/route")?;
        let routes = routes.lines().skip(1).filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            // Addresses are printed as if they were numbers of this CPU.
            let address = |field: &str| {
                let number = u32::from_str_radix(field, 16).ok()?;
                Some(u32::from_be_bytes(number.to_ne_bytes()))
            };
            let flags = u32::from_str_radix(fields.get(3)?, 16).ok()?;
            let metric: u32 = fields.get(6)?.parse().ok()?;
            let (network, mask) = (address(fields[1])?, address(fields.get(7)?)?);
            let matches = is_usable(flags) && u32::from(target) & mask == network;
            matches.then(|| (mask.count_ones(), metric, fields[0].to_string()))
        });
        best(routes)
    }

    fn route_v6(&self, target: Ipv6Addr) -> Option<String> {
        let routes = self.read("proc/net/ipv6_route")?;
        let routes = routes.lines().filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            let network = u128::from_str_radix(fields.first()?, 16).ok()?;
            let length = u32::from_str_radix(fields.get(1)?, 16).ok()?;
            let metric = u32::from_str_radix(fields.get(5)?, 16).ok()?;
            let flags = u32::from_str_radix(fields.get(8)?, 16).ok()?;
            let mask = u128::MAX.checked_shl(128_u32.checked_sub(length)?);
            let mask = mask.unwrap_or(0);
            let matches = is_usable(flags) && u128::from(target) & mask == network;
            matches.then(|| (length, metric, fields.get(9).unwrap_or(&"").to_string()))
        });
        best(routes)
    }

    /// How often each interrupt was handled by `cpu` so far.
    pub(crate) fn interrupts_on(&self, cpu: usize) -> Option<HashMap<u32, u64>> {
        let table = self.read("proc/interrupts")?;
        let mut lines = table.lines();
        // Only CPUs that are online have a column.
        let name = format!("CPU{cpu}");
        let column = lines.next()?.split_whitespace().position(|c| c == name)?;
        let counts = lines.filter_map(|line| {
            let (irq, counts) = line.split_once(':')?;
            // Others than those of devices have names.
            let irq = irq.trim().parse().ok()?;
            let count = counts.split_whitespace().nth(column)?.parse().ok()?;
            Some((irq, count))
        });
        Some(counts.collect())
    }
}

/// Whether a route is up and does not reject packets.
fn is_usable(flags: u32) -> bool {
    const RTF_UP: u32 = 0x1;
    const RTF_REJECT: u32 = 0x200;
    flags & RTF_UP != 0 && flags & RTF_REJECT == 0
}

/// The device of the most specific route, from (prefix length, metric, device).
fn best(routes: impl Iterator<Item = (u32, u32, String)>) -> Option<String> {
    let best = routes.min_by_key(|(length, metric, _)| (128 - length, *metric));
    best.map(|(_, _, device)| device)
}

/// Parse a list like `0-3,8`, as the kernel writes them.
fn parse_list(list: &str) -> Option<Vec<RangeInclusive<usize>>> {
    let parts = list.trim().split(',').filter(|part| !part.is_empty());
    let ranges = parts.map(|part| {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        Some(first.parse().ok()?..=last.parse().ok()?)
    });
    ranges.collect()
}

#[cfg(test)]
pub(crate) mod fixture {
    use super::*;

    /// A machine about which nothing is known but what a test says.
    pub(crate) struct Fixture(tempfile::TempDir);

    impl Fixture {
        pub(crate) fn new(files: &[(&str, &str)]) -> Self {
            let fixture = Self(tempfile::tempdir().unwrap());
            files
                .iter()
                .for_each(|(path, content)| fixture.write(path, content));
            fixture
        }

        pub(crate) fn write(&self, path: &str, content: &str) {
            let path = self.0.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        pub(crate) fn link(&self, path: &str, to: &str) {
            std::os::unix::fs::symlink(to, self.0.path().join(path)).unwrap();
        }

        pub(crate) fn machine(&self) -> Machine {
            self.with_open_files(None)
        }

        pub(crate) fn with_open_files(&self, limit: Option<u64>) -> Machine {
            Machine::at(self.0.path(), limit)
        }
    }

    /// The defaults of the kernel.
    pub(crate) const PORTS: &[(&str, &str)] = &[
        ("proc/sys/net/ipv4/ip_local_port_range", "32768\t60999\n"),
        ("proc/sys/net/ipv4/ip_local_reserved_ports", "\n"),
        ("proc/sys/net/ipv4/tcp_max_tw_buckets", "65536\n"),
        ("proc/sys/net/ipv4/tcp_tw_reuse", "2\n"),
        ("proc/sys/net/ipv4/tcp_timestamps", "1\n"),
    ];
}

#[cfg(test)]
mod tests {
    use super::fixture::{Fixture, PORTS};
    use super::*;
    use netanvil_types::NetAnvilError;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn a_lack_of_files_is_known_from_the_text_of_an_error() {
        let engine_says = |errno| {
            let error = io::Error::from_raw_os_error(errno);
            NetAnvilError::Engine(format!("cannot create the I/O runtime: {error}"))
        };
        assert!(is_out_of_files(&engine_says(libc::EMFILE)));
        assert!(!is_out_of_files(&engine_says(libc::EACCES)));
        assert!(is_out_of_files(&io::Error::from_raw_os_error(libc::EMFILE)));
    }

    #[test]
    fn nothing_is_known_without_files() {
        let machine = Fixture::new(&[]).machine();
        assert_eq!(machine.open_files(), None);
        assert_eq!(machine.local_ports(), None);
        assert_eq!(machine.port_rest(ip("192.0.2.1")), None);
        assert_eq!(machine.most_resting_ports(), None);
        assert_eq!(machine.cpu_quota(), None);
        assert!(machine.throttling().is_empty());
        assert_eq!(machine.quota_used_up(), None);
        assert_eq!(machine.allows_real_time(), None);
        assert_eq!(machine.nic_towards(ip("192.0.2.1")), None);
        assert_eq!(machine.interrupts_on(0), None);
    }

    #[test]
    fn what_cannot_be_understood_is_not_known() {
        const FILES: [&str; 12] = [
            "proc/interrupts",
            "proc/net/fib_trie",
            "proc/net/ipv6_route",
            "proc/net/route",
            "proc/self/limits",
            "proc/self/status",
            "proc/sys/net/ipv4/ip_local_port_range",
            "proc/sys/net/ipv4/ip_local_reserved_ports",
            "proc/sys/net/ipv4/tcp_max_tw_buckets",
            "proc/sys/net/ipv4/tcp_tw_reuse",
            "sys/fs/cgroup/cpu.max",
            "sys/fs/cgroup/cpu.stat",
        ];
        // The last is longer than any prefix of an address can be.
        let far_too_long = format!("{0} ff {0} 00 {0} 0 0 0 1 eth0", "0".repeat(32));
        let lines = ["", "x", "-1 -1", "x x x x x x x x x x x x", &far_too_long];
        for line in lines {
            let fixture = Fixture::new(&FILES.map(|file| (file, line)));
            fixture.write("proc/self/cgroup", "0::/\n");
            let machine = fixture.machine();
            assert_eq!(machine.local_ports(), None, "{line}");
            assert_eq!(machine.port_rest(ip("127.0.0.1")), None, "{line}");
            assert_eq!(machine.most_resting_ports(), None, "{line}");
            assert_eq!(machine.cpu_quota(), None, "{line}");
            assert!(machine.throttling().is_empty(), "{line}");
            assert_eq!(machine.allows_real_time(), None, "{line}");
            assert_eq!(machine.route_v4(Ipv4Addr::LOCALHOST), None, "{line}");
            assert_eq!(machine.route_v6(Ipv6Addr::UNSPECIFIED), None, "{line}");
            assert_eq!(machine.interrupts_on(0), None, "{line}");
        }
    }

    #[test]
    fn only_files_that_are_in_the_way_count_as_open() {
        let fixture = Fixture::new(&[("proc/self/fd/0", "")]);
        let open = |limit| fixture.with_open_files(Some(limit)).open_files();
        for (number, file) in [
            ("1", "pipe:[17]"),
            ("3", "socket:[18]"),
            ("4", "/proc/123/fd"),
            ("20", "/var/lock/one"),
        ] {
            fixture.link(&format!("proc/self/fd/{number}"), file);
        }
        assert_eq!(open(21), Some((3, 21)));
        assert_eq!(open(20), Some((2, 20)));

        // The connection may be closed soon, but nobody closes the listener.
        for (number, inode) in [("5", 19), ("6", 20), ("7", 21)] {
            fixture.link(
                &format!("proc/self/fd/{number}"),
                &format!("socket:[{inode}]"),
            );
        }
        let sockets = |state, inode| {
            format!(
                "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   \
                 uid  timeout inode\n   0: 0100007F:2382 00000000:0000 {state} \
                 00000000:00000000 00:00000000 00000000     0        0 {inode} 1 0 100 0 0 10 0\n"
            )
        };
        fixture.write("proc/net/tcp", &sockets("0A", 19));
        assert_eq!(open(20), Some((3, 20)));
        fixture.write("proc/net/tcp6", &sockets("01", 20));
        assert_eq!(open(20), Some((3, 20)));
        fixture.write("proc/net/tcp6", &sockets("0A", 21));
        assert_eq!(open(20), Some((4, 20)));
        let table = "Num       RefCount Protocol Flags    Type St Inode Path\n\
                     0000000000000000: 00000003 00000000 00000000 0001 03 18\n";
        fixture.write("proc/net/unix", table);
        assert_eq!(open(20), Some((5, 20)));
    }

    /// Relies on the order of the tables of this kernel.
    #[test]
    fn a_listener_opened_after_connections_is_found() {
        use std::os::fd::AsRawFd;
        let inode = |socket: &dyn AsRawFd| {
            let link = fs::read_link(format!("/proc/self/fd/{}", socket.as_raw_fd()));
            let link = link.unwrap().to_string_lossy().into_owned();
            link.trim_start_matches("socket:[")
                .trim_end_matches(']')
                .to_string()
        };
        let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let connection = std::net::TcpStream::connect(first.local_addr().unwrap()).unwrap();
        let listeners = [first, std::net::TcpListener::bind("127.0.0.1:0").unwrap()];
        let lasting = Machine::this().lasting_sockets().unwrap();
        for listener in &listeners {
            assert!(lasting.contains(&inode(listener)), "{listener:?}");
        }
        assert!(!lasting.contains(&inode(&connection)));
    }

    #[test]
    fn reserved_ports_are_not_available() {
        let fixture = Fixture::new(PORTS);
        let available = || fixture.machine().local_ports().map(|p| p.available());
        assert_eq!(available(), Some(28_232));
        let set = |name: &str, value| fixture.write(&format!("proc/sys/net/ipv4/{name}"), value);
        // Some of them are outside the range.
        set("ip_local_reserved_ports", "80,32760-32769,40000\n");
        assert_eq!(available(), Some(28_229));
        set("ip_local_reserved_ports", "1-65535\n");
        assert_eq!(available(), Some(0));
        set("ip_local_port_range", "9 1");
        assert_eq!(available(), None);
        set("ip_local_port_range", "all");
        assert_eq!(available(), None);
    }

    #[test]
    fn ports_rest_unless_they_may_be_reused() {
        let fixture = Fixture::new(PORTS);
        let rest = |target| fixture.machine().port_rest(ip(target));
        let set = |name: &str, value| fixture.write(&format!("proc/sys/net/ipv4/{name}"), value);
        let second = Some(Duration::from_secs(1));
        assert_eq!(rest("192.0.2.1"), Some(TIME_WAIT));
        assert_eq!(rest("127.0.0.1"), second);
        assert_eq!(rest("::1"), second);
        assert_eq!(rest("::ffff:127.0.0.1"), second);
        set("tcp_tw_reuse", "1\n");
        assert_eq!(rest("192.0.2.1"), second);
        set("tcp_tw_reuse_delay", "200\n");
        assert_eq!(rest("192.0.2.1"), Some(Duration::from_millis(200)));
        set("tcp_timestamps", "0\n");
        assert_eq!(rest("192.0.2.1"), Some(TIME_WAIT));
        set("tcp_tw_reuse", "0\n");
        assert_eq!(rest("127.0.0.1"), Some(TIME_WAIT));
        assert_eq!(fixture.machine().most_resting_ports(), Some(65_536));
    }

    #[test]
    fn fast_open_has_a_bit_for_clients() {
        let fixture = Fixture::new(&[]);
        assert_eq!(fixture.machine().allows_fast_open(), None);
        for (value, expected) in [("0", false), ("1", true), ("2", false), ("1027", true)] {
            fixture.write("proc/sys/net/ipv4/tcp_fastopen", &format!("{value}\n"));
            assert_eq!(fixture.machine().allows_fast_open(), Some(expected));
        }
    }

    #[test]
    fn the_strictest_quota_of_all_parents_applies() {
        let fixture = Fixture::new(&[
            ("proc/self/cgroup", "0::/pods/one\n"),
            ("sys/fs/cgroup/pods/cpu.max", "150000 100000\n"),
            ("sys/fs/cgroup/pods/one/cpu.max", "max 100000\n"),
        ]);
        assert_eq!(fixture.machine().cpu_quota(), Some(1.5));
        fixture.write("sys/fs/cgroup/pods/one/cpu.max", "50000 100000\n");
        assert_eq!(fixture.machine().cpu_quota(), Some(0.5));
        fixture.write(
            "sys/fs/cgroup/pods/one/cpu.stat",
            "usage_usec 9\nnr_periods 7\nnr_throttled 3\n",
        );
        assert_eq!(fixture.machine().quota_used_up(), Some(3));
        let throttling: Vec<_> = fixture.machine().throttling().into_values().collect();
        assert_eq!(
            throttling,
            [Throttling {
                periods: 7,
                throttled: 3
            }]
        );
    }

    #[test]
    fn a_container_sees_its_quota_at_the_root_of_the_mount() {
        // The namespace hides the path, or it is the one of the host.
        for path in ["/", "/docker/0123", "/../0123"] {
            let v2 = Fixture::new(&[
                ("proc/self/cgroup", &format!("0::{path}\n")),
                ("sys/fs/cgroup/cpu.max", "200000 100000\n"),
            ]);
            assert_eq!(v2.machine().cpu_quota(), Some(2.0), "{path}");
        }
        for mount in ["cpu,cpuacct", "cpu"] {
            let v1 = Fixture::new(&[
                (
                    "proc/self/cgroup",
                    "5:cpuset:/x\n4:cpu,cpuacct:/docker/0123\n0::/\n",
                ),
                (
                    &format!("sys/fs/cgroup/{mount}/cpu.cfs_quota_us"),
                    "50000\n",
                ),
                (
                    &format!("sys/fs/cgroup/{mount}/cpu.cfs_period_us"),
                    "100000\n",
                ),
            ]);
            assert_eq!(v1.machine().cpu_quota(), Some(0.5), "{mount}");
            v1.write(&format!("sys/fs/cgroup/{mount}/cpu.cfs_quota_us"), "-1\n");
            assert_eq!(v1.machine().cpu_quota(), None, "{mount}");
        }
    }

    #[test]
    fn real_time_priority_needs_a_capability_or_a_limit() {
        let allowed = |capabilities: &str, limit: &str| {
            Fixture::new(&[
                (
                    "proc/self/status",
                    &format!("Name:\tx\nCapEff:\t{capabilities}\n"),
                ),
                (
                    "proc/self/limits",
                    &format!("Max realtime priority     {limit}                    {limit}\n"),
                ),
            ])
            .machine()
            .allows_real_time()
        };
        assert_eq!(allowed("00000000a80425fb", "0"), Some(false));
        assert_eq!(allowed("0000000000800000", "0"), Some(true));
        assert_eq!(allowed("0000000000000000", "95"), Some(true));
        assert_eq!(allowed("?", "0"), None);
    }

    const ROUTES: &str = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
wlan0\t00000000\t010200C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
eth0\t00000000\t010200C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
eth1\t0000000A\t00000000\t0001\t0\t0\t900\t000000FF\t0\t0\t0
*\t0002000A\t00000000\t0201\t0\t0\t0\t00FFFFFF\t0\t0\t0
";

    /// As printed by a virtual machine, shortened.
    const TRIE: &str = "\
Local:
  +-- 0.0.0.0/0 3 0 5
     +-- 127.0.0.0/8 2 0 2
        +-- 127.0.0.0/31 1 0 0
           |-- 127.0.0.0
              /8 host LOCAL
           |-- 127.0.0.1
              /32 host LOCAL
        |-- 127.255.255.255
           /32 link BROADCAST
     |-- 192.0.2.2
        /32 host LOCAL
";

    #[test]
    fn the_most_specific_route_leads_to_a_target() {
        let fixture = Fixture::new(&[("proc/net/route", ROUTES)]);
        let device = |target: &str| fixture.machine().route_v4(target.parse().unwrap());
        assert_eq!(device("198.51.100.1").unwrap(), "eth0");
        assert_eq!(device("10.1.2.3").unwrap(), "eth1");
        // The more specific route rejects packets.
        assert_eq!(device("10.0.2.3").unwrap(), "eth1");

        let zeros = "0".repeat(32);
        let line = |network: &str, length, metric, flags, device| {
            format!("{network} {length} {zeros} 00 {zeros} {metric} 00000001 00000000 {flags} {device}\n")
        };
        let routes = [
            line(&zeros, "00", "00000400", "00000003", "eth0"),
            line(
                "20010db8000000000000000000000000",
                "20",
                "00000400",
                "00000001",
                "eth1",
            ),
            line(
                "20010db8000000000000000000000001",
                "80",
                "00000000",
                "80200001",
                "lo",
            ),
            line(&zeros, "00", "ffffffff", "00200200", "lo"),
        ];
        fixture.write("proc/net/ipv6_route", &routes.concat());
        let device = |target: &str| fixture.machine().route_v6(target.parse().unwrap());
        assert_eq!(device("2001:db9::1").unwrap(), "eth0");
        assert_eq!(device("2001:db8::2").unwrap(), "eth1");
        assert_eq!(device("2001:db8::1").unwrap(), "lo");
    }

    #[test]
    fn a_nic_is_the_hardware_behind_a_route() {
        let fixture = Fixture::new(&[
            ("proc/net/route", ROUTES),
            ("proc/net/fib_trie", TRIE),
            ("sys/devices/pci/virtio9/driver", ""),
            ("sys/devices/pci/numa_node", "1\n"),
            ("sys/devices/pci/msi_irqs/51", "msix\n"),
            ("sys/devices/pci/msi_irqs/52", "msix\n"),
            (
                "sys/class/net/eth0/queues/rx-0/rps_cpus",
                "00000000,00000000\n",
            ),
            ("sys/class/net/eth0/queues/rx-1/rps_cpus", "0\n"),
            ("sys/class/net/eth0/queues/tx-0/xps_cpus", "f\n"),
            ("sys/class/net/eth1/queues/rx-0/rps_cpus", "0\n"),
        ]);
        fixture.link("sys/class/net/eth0/device", "../../../devices/pci/virtio9");
        let nic = |target| fixture.machine().nic_towards(ip(target));
        let mut found = nic("198.51.100.1").unwrap();
        found.interrupts.sort_unstable();
        let expected = Nic {
            name: "eth0".into(),
            receive_queues: 2,
            spreads_in_software: false,
            numa_domain: Some(1),
            interrupts: vec![51, 52],
        };
        assert_eq!(found, expected);
        // Another way to write it.
        assert_eq!(nic("::ffff:198.51.100.1").unwrap().name, "eth0");
        // This machine, a loopback address and a virtual device.
        for target in ["192.0.2.2", "127.0.0.1", "127.9.9.9", "::1", "10.1.2.3"] {
            assert_eq!(nic(target), None, "{target}");
        }
        fixture.write("sys/class/net/eth0/queues/rx-1/rps_cpus", "0000,0000c000\n");
        assert!(nic("198.51.100.1").unwrap().spreads_in_software);
        fixture.write("sys/devices/pci/numa_node", "-1\n");
        assert_eq!(nic("198.51.100.1").unwrap().numa_domain, None);
    }

    #[test]
    fn interrupts_are_counted_by_cpu() {
        let table = "           CPU0       CPU2
 24:          1          5  IO-APIC   5-edge      ACPI:Ged
 52:          0     305016 PCI-MSIX-0000:00:0a.0   1-edge      virtio9-input.0
NMI:          7          8   Non-maskable interrupts
";
        let machine = Fixture::new(&[("proc/interrupts", table)]);
        let machine = machine.machine();
        let expected = HashMap::from([(24, 5), (52, 305_016)]);
        assert_eq!(machine.interrupts_on(2), Some(expected));
        assert_eq!(machine.interrupts_on(1), None);
    }

    /// The formats above are those of real kernels.
    #[test]
    fn this_machine_can_be_read() {
        let machine = Machine::this();
        let (open, limit) = machine.open_files().unwrap();
        assert!(open > 0 && open < limit, "{open} {limit}");
        assert!(machine.local_ports().unwrap().available() > 0);
        assert!(machine.allows_real_time().is_some());
        assert!(!machine.cpu_groups().is_empty());
        assert!(machine.port_rest(ip("192.0.2.77")).is_some());
        let cpu = netanvil_core::isolation::allowed_cpus().first().unwrap();
        assert!(machine.interrupts_on(cpu.0).is_some());
        assert_eq!(machine.is_own_v4(Ipv4Addr::LOCALHOST), Some(true));
    }
}
