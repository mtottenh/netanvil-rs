//! What limited the machine during a test, as far as the kernel counts it.
//!
//! These are hints for tests with a high load. Below that, or if a file that is
//! needed is missing, there is nothing to say.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use netanvil_core::isolation::CoreLayout;
use netanvil_core::TestResult;
use netanvil_types::TestConfig;

use crate::machine::{Machine, Nic, Throttling};
use crate::preflight::destinations;

/// Requests per second for which one CPU can surely do the receive work of the
/// kernel. A guess on the safe side: it would be a few hundred thousand packets.
const EASY_RATE: f64 = 50_000.0;

/// Interrupts per second that delay a noticeable part of the requests: each
/// takes some microseconds, together with the packets that it is about.
const MANY_INTERRUPTS: f64 = 5_000.0;

/// With fewer workers, chance decides about the share of reads on the right CPU.
const MANY_WORKERS: usize = 8;

/// Sampled reads that are enough to judge that share.
const ENOUGH_READS: u64 = 1_000;

/// The state of the machine at the start of a test.
pub(crate) struct Watch {
    machine: Machine,
    started: Instant,
    timer: Option<usize>,
    workers: Vec<Option<usize>>,
    throttling: HashMap<PathBuf, Throttling>,
    /// Handled by the CPU of the timer thread.
    interrupts: Option<HashMap<u32, u64>>,
}

impl Watch {
    pub(crate) fn start(machine: Machine, layout: &CoreLayout) -> Self {
        Self {
            timer: layout.timer,
            workers: layout.workers.clone(),
            throttling: machine.throttling(),
            interrupts: layout.timer.and_then(|cpu| machine.interrupts_on(cpu)),
            started: Instant::now(),
            machine,
        }
    }

    /// Look at the machine again, and explain what the test may have suffered
    /// from.
    pub(crate) fn finish(&self, config: &TestConfig, result: &TestResult) -> Vec<String> {
        let rate = result.request_rate;
        self.explain(config, rate, result.received_on_cpu, self.started.elapsed())
    }

    fn explain(
        &self,
        config: &TestConfig,
        rate: f64,
        received_on_cpu: (u64, u64),
        time: Duration,
    ) -> Vec<String> {
        let mut warnings = Vec::new();
        warnings.extend(self.throttled());
        let interrupts = self.interrupts_since_start();
        let per_second = |count: u64| count as f64 / time.as_secs_f64().max(0.001);
        let all = per_second(interrupts.values().sum());
        // Finding the device can take a while, because it can need DNS.
        if rate < EASY_RATE && all < MANY_INTERRUPTS {
            return warnings;
        }
        let Some(nic) = self.nic(config) else {
            return warnings;
        };
        let own = nic.interrupts.iter().filter_map(|irq| interrupts.get(irq));
        warnings.extend(self.interrupted_timer(&nic, per_second(own.sum())));
        if rate >= EASY_RATE {
            warnings.extend(self.few_queues(&nic, rate));
            warnings.extend(self.distant_workers(&nic));
            warnings.extend(self.wrong_cpu(&nic, received_on_cpu));
        }
        warnings
    }

    fn throttled(&self) -> Option<String> {
        let after = self.machine.throttling();
        let since_start = after.iter().filter_map(|(group, after)| {
            let before = self.throttling.get(group)?;
            Some(Throttling {
                periods: after.periods.checked_sub(before.periods)?,
                throttled: after.throttled.checked_sub(before.throttled)?,
            })
        });
        let Throttling { periods, throttled } = since_start.max_by_key(|t| t.throttled)?;
        // Fewer do not even show in the p99.
        (throttled >= 2 && throttled * 100 >= periods).then(|| {
            format!(
                "the kernel stopped this process because it had used up its CPU quota (a cgroup \
                 limit), in {throttled} of {periods} periods during the test. The latencies \
                 include that time. Raise or remove the quota (such as the CPU limit of a \
                 container), or lower the rate"
            )
        })
    }

    fn interrupts_since_start(&self) -> HashMap<u32, u64> {
        let after = self.timer.and_then(|cpu| self.machine.interrupts_on(cpu));
        let (Some(before), Some(after)) = (&self.interrupts, after) else {
            return HashMap::new();
        };
        let new = after.into_iter().filter_map(|(irq, count)| {
            let before = before.get(&irq)?;
            Some((irq, count.checked_sub(*before)?))
        });
        new.collect()
    }

    /// The device of all targets, if it is the same.
    fn nic(&self, config: &TestConfig) -> Option<Nic> {
        let mut found: Option<Nic> = None;
        for destination in destinations(config)? {
            // The first address is the one that is used unless it fails.
            let addr = *destination.addrs(config)?.first()?;
            let nic = self.machine.nic_towards(addr.ip())?;
            if found.as_ref().is_some_and(|other| other.name != nic.name) {
                return None;
            }
            found = Some(nic);
        }
        found
    }

    fn interrupted_timer(&self, nic: &Nic, per_second: f64) -> Option<String> {
        let timer = self.timer?;
        (per_second >= MANY_INTERRUPTS).then(|| {
            format!(
                "{} interrupted CPU {timer} {per_second:.0} times per second. That is the CPU of \
                 the timer thread, which sends requests late because of it. Move these interrupts \
                 to other CPUs (/proc/irq/N/smp_affinity_list, and stop irqbalance or exclude \
                 them there), or keep the test off this CPU with taskset",
                nic.name
            )
        })
    }

    fn few_queues(&self, nic: &Nic, rate: f64) -> Option<String> {
        let (queues, workers) = (nic.receive_queues, self.workers.len());
        let matters = queues > 0 && queues < workers && rate >= EASY_RATE * queues as f64;
        (matters && !nic.spreads_in_software).then(|| {
            format!(
                "{} has {queues} receive queues for {workers} workers, so {queues} CPUs did the \
                 receive work for {rate:.0} requests per second. If they were busy, that limited \
                 the test. Use more queues if the device has them (ethtool -L), or let the kernel \
                 spread the work (/sys/class/net/{}/queues/rx-*/rps_cpus)",
                nic.name, nic.name
            )
        })
    }

    fn distant_workers(&self, nic: &Nic) -> Option<String> {
        let (node, cpus) = nic.node.as_ref()?;
        let cpus: HashSet<_> = cpus.iter().collect();
        let distant = self.workers.iter().flatten();
        let distant = distant.filter(|cpu| !cpus.contains(cpu)).count();
        // Otherwise there is nothing better on one machine. The other two are
        // the timer thread and the coordinator.
        let would_fit = self.workers.len() + 2 <= cpus.len();
        (distant > 0 && would_fit).then(|| {
            format!(
                "{distant} of {} workers ran on another NUMA node than {}, which is at node \
                 {node}. Every packet for them crosses between the nodes. All would fit on that \
                 node: start this program with numactl --cpunodebind={node} --membind={node}",
                self.workers.len(),
                nic.name
            )
        })
    }

    fn wrong_cpu(&self, nic: &Nic, (hits, misses): (u64, u64)) -> Option<String> {
        let reads = hits + misses;
        let matters = self.workers.len() > MANY_WORKERS && reads >= ENOUGH_READS;
        (matters && hits * 2 < reads).then(|| {
            format!(
                "only {:.0}% of the sampled responses arrived on the CPU of the worker that was \
                 waiting for them. The others cost a wakeup across CPUs. Let {} deliver them to the \
                 right one: aRFS if its driver has it (ethtool -K {} ntuple on), otherwise RFS \
                 (net.core.rps_sock_flow_entries and rps_flow_cnt of each queue)",
                hits as f64 / reads as f64 * 100.0,
                nic.name,
                nic.name
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::fixture::Fixture;

    /// A machine with two nodes of 16 CPUs each, whose target is behind a device
    /// at node 1 with two queues. The interrupt of one goes to CPU 0.
    fn machine() -> Fixture {
        let fixture = Fixture::new(&[
            (
                "proc/net/route",
                "Iface Destination Gateway Flags RefCnt Use Metric Mask\n\
                 eth0 00000000 010200C0 0003 0 0 0 00000000\n",
            ),
            ("proc/net/fib_trie", "Local:\n"),
            ("sys/class/net/eth0/device/numa_node", "1\n"),
            ("sys/class/net/eth0/device/msi_irqs/52", "msix\n"),
            ("sys/class/net/eth0/queues/rx-0/rps_cpus", "0\n"),
            ("sys/class/net/eth0/queues/rx-1/rps_cpus", "0\n"),
            ("sys/devices/system/node/online", "0-1\n"),
            ("sys/devices/system/node/node1/cpulist", "16-31\n"),
            ("proc/self/cgroup", "0::/\n"),
            ("sys/fs/cgroup/cpu.max", "400000 100000\n"),
        ]);
        interrupts(&fixture, 1_000, 2_000);
        throttled(&fixture, 50, 7);
        fixture
    }

    fn interrupts(fixture: &Fixture, nic: u64, disk: u64) {
        let table =
            format!("      CPU0  CPU1\n 36: {disk} 0 virtio1-req.0\n 52: {nic} 0 input.0\n");
        fixture.write("proc/interrupts", &table);
    }

    fn throttled(fixture: &Fixture, periods: u64, throttled: u64) {
        let stat = format!("usage_usec 1\nnr_periods {periods}\nnr_throttled {throttled}\n");
        fixture.write("sys/fs/cgroup/cpu.stat", &stat);
    }

    fn start(fixture: &Fixture, first_worker: usize, workers: usize) -> Watch {
        let layout = CoreLayout {
            timer: Some(0),
            workers: (first_worker..).take(workers).map(Some).collect(),
            coordinator: None,
        };
        Watch::start(fixture.machine(), &layout)
    }

    /// What there is to say after 10 s.
    fn after(watch: &Watch, target: &str, rate: f64, received: (u64, u64)) -> Vec<String> {
        let config = TestConfig {
            targets: vec![target.into()],
            ..Default::default()
        };
        watch.explain(&config, rate, received, Duration::from_secs(10))
    }

    const FAR: &str = "http://198.51.100.1/";

    #[track_caller]
    fn assert_only(warnings: &[String], expected: &str) {
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(expected), "{warnings:?}");
    }

    #[test]
    fn an_easy_test_is_not_commented() {
        let fixture = machine();
        let watch = start(&fixture, 1, 10);
        interrupts(&fixture, 40_000, 90_000);
        throttled(&fixture, 150, 7);
        assert!(after(&watch, FAR, 40_000.0, (0, 5_000)).is_empty());
    }

    #[test]
    fn a_hard_test_against_this_machine_is_not_commented() {
        let fixture = machine();
        let watch = start(&fixture, 1, 10);
        interrupts(&fixture, 1_000_000, 2_000);
        assert!(after(&watch, "http://127.0.0.1/", 500_000.0, (0, 5_000)).is_empty());
    }

    #[test]
    fn nothing_is_said_without_facts() {
        let fixture = Fixture::new(&[]);
        let watch = start(&fixture, 1, 10);
        assert!(after(&watch, FAR, 500_000.0, (0, 5_000)).is_empty());
    }

    #[test]
    fn a_quota_matters_if_it_was_used_up() {
        let fixture = machine();
        let watch = start(&fixture, 16, 2);
        throttled(&fixture, 150, 8);
        assert!(after(&watch, FAR, 10.0, (0, 0)).is_empty());
        throttled(&fixture, 150, 19);
        assert_only(&after(&watch, FAR, 10.0, (0, 0)), "in 12 of 100 periods");
        // Not even one percent of the time.
        throttled(&fixture, 1_000, 9);
        assert!(after(&watch, FAR, 10.0, (0, 0)).is_empty());
    }

    #[test]
    fn only_interrupts_of_the_device_on_the_cpu_of_the_timer_count() {
        let fixture = machine();
        let watch = start(&fixture, 16, 2);
        interrupts(&fixture, 2_000, 900_000);
        assert!(after(&watch, FAR, 10.0, (0, 0)).is_empty());
        interrupts(&fixture, 61_000, 2_000);
        assert_only(
            &after(&watch, FAR, 10.0, (0, 0)),
            "eth0 interrupted CPU 0 6000 times",
        );
    }

    #[test]
    fn queues_matter_if_each_has_much_to_do() {
        let fixture = machine();
        let watch = start(&fixture, 16, 4);
        assert!(after(&watch, FAR, 90_000.0, (0, 0)).is_empty());
        let warnings = after(&watch, FAR, 100_000.0, (0, 0));
        assert_only(&warnings, "2 receive queues for 4 workers");
        fixture.write("sys/class/net/eth0/queues/rx-0/rps_cpus", "ff\n");
        assert!(after(&watch, FAR, 100_000.0, (0, 0)).is_empty());
        fixture.write("sys/class/net/eth0/queues/rx-0/rps_cpus", "0\n");
        assert!(after(&start(&fixture, 16, 2), FAR, 100_000.0, (0, 0)).is_empty());
    }

    #[test]
    fn workers_belong_to_the_node_of_the_device_if_they_fit() {
        let fixture = machine();
        let distant =
            |first, workers| after(&start(&fixture, first, workers), FAR, 60_000.0, (0, 0));
        assert_only(&distant(14, 14), "2 of 14 workers ran on another NUMA node");
        assert!(distant(16, 14).is_empty());
        assert!(distant(14, 15).is_empty());
    }

    #[test]
    fn responses_should_arrive_where_they_are_needed() {
        let fixture = machine();
        let received =
            |workers, counts| after(&start(&fixture, 16, workers), FAR, 60_000.0, counts);
        assert_only(
            &received(9, (300, 700)),
            "only 30% of the sampled responses",
        );
        assert_only(&received(9, (0, 1_000)), "only 0% of the sampled responses");
        assert!(received(9, (500, 500)).is_empty());
        assert!(received(9, (10, 700)).is_empty());
        assert!(received(9, (0, 0)).is_empty());
        assert!(received(8, (300, 700)).is_empty());
    }

    #[test]
    fn targets_behind_different_devices_are_not_judged() {
        let fixture = machine();
        let watch = start(&fixture, 16, 4);
        let mut config = TestConfig {
            targets: vec![FAR.into(), "http://127.0.0.1/".into()],
            ..Default::default()
        };
        let mut explain = |targets: Option<Vec<String>>| {
            config.targets = targets.unwrap_or(config.targets.clone());
            watch.explain(&config, 200_000.0, (0, 0), Duration::from_secs(10))
        };
        assert!(explain(None).is_empty());
        let same = ["http://198.51.100.1/a", "http://198.51.100.2/"];
        assert_eq!(explain(Some(same.map(String::from).to_vec())).len(), 1);
    }
}
