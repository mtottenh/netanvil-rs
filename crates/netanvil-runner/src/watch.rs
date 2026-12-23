//! What limited the machine during a test, as far as the kernel counts it.
//!
//! These are hints for tests with a high load. Below that, or if a file that is
//! needed is missing, there is nothing to say.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use netanvil_core::isolation::allowed_cpus;
use netanvil_core::placement::{is_layout_chosen, CoreLayout};
use netanvil_core::TestResult;
use netanvil_topology::{CpuId, CpuSet, NumaDomainId, Topology};

use crate::machine::{Machine, Nic, Throttling};
use crate::servers::Destinations;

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
    timer: Option<CpuId>,
    workers: Vec<Option<CpuId>>,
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
            interrupts: layout.timer.and_then(|cpu| machine.interrupts_on(cpu.0)),
            started: Instant::now(),
            machine,
        }
    }

    /// Look at the machine again, and explain what the test may have suffered
    /// from. To be called where [`allowed_cpus`] are those of the test.
    pub(crate) fn finish(
        &self,
        destinations: Option<&Destinations>,
        result: &TestResult,
    ) -> Vec<String> {
        let (rate, received_on_cpu) = (result.request_rate, result.received_on_cpu);
        let time = self.started.elapsed();
        let cpus = || (Topology::detect(), allowed_cpus());
        self.explain(destinations, rate, received_on_cpu, time, cpus)
    }

    fn explain(
        &self,
        destinations: Option<&Destinations>,
        rate: f64,
        received_on_cpu: (u64, u64),
        time: Duration,
        cpus: impl FnOnce() -> (Topology, CpuSet),
    ) -> Vec<String> {
        let mut warnings = Vec::new();
        warnings.extend(self.throttled_since_start().and_then(throttled));
        let interrupts = self.interrupts_since_start();
        let per_second = |count: u64| count as f64 / time.as_secs_f64().max(0.001);
        let all = per_second(interrupts.values().sum());
        // Finding the device can need DNS.
        if rate < EASY_RATE && all < MANY_INTERRUPTS {
            return warnings;
        }
        let Some(nic) = destinations.and_then(|d| self.nic(d)) else {
            return warnings;
        };
        let own = nic.interrupts.iter().filter_map(|irq| interrupts.get(irq));
        let own = per_second(own.sum());
        warnings.extend(self.timer.and_then(|cpu| interrupted_timer(&nic, cpu, own)));
        if rate >= EASY_RATE {
            warnings.extend(few_queues(&nic, self.workers.len(), rate));
            let (topology, usable) = cpus();
            let is_chosen = is_layout_chosen();
            warnings.extend(distant_workers(
                &nic,
                &self.workers,
                &topology,
                &usable,
                is_chosen,
            ));
            warnings.extend(wrong_cpu(&nic, self.workers.len(), received_on_cpu));
        }
        warnings
    }

    /// Of the quota that was used up most often.
    fn throttled_since_start(&self) -> Option<Throttling> {
        let after = self.machine.throttling();
        let since_start = after.iter().filter_map(|(group, after)| {
            let before = self.throttling.get(group)?;
            Some(Throttling {
                periods: after.periods.checked_sub(before.periods)?,
                throttled: after.throttled.checked_sub(before.throttled)?,
            })
        });
        since_start.max_by_key(|t| t.throttled)
    }

    fn interrupts_since_start(&self) -> HashMap<u32, u64> {
        let after = self.timer.and_then(|cpu| self.machine.interrupts_on(cpu.0));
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
    fn nic(&self, destinations: &Destinations) -> Option<Nic> {
        let mut found: Option<Nic> = None;
        for server in destinations.servers()? {
            let nic = self.machine.nic_towards(server.addrs[0].ip())?;
            if found.as_ref().is_some_and(|other| other.name != nic.name) {
                return None;
            }
            found = Some(nic);
        }
        found
    }
}

// --- What to make of these facts -------------------------------------------------

fn throttled(Throttling { periods, throttled }: Throttling) -> Option<String> {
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

/// `per_second` counts what the device made the CPU of the timer thread do.
fn interrupted_timer(nic: &Nic, timer: CpuId, per_second: f64) -> Option<String> {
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

fn few_queues(nic: &Nic, workers: usize, rate: f64) -> Option<String> {
    let queues = nic.receive_queues;
    let matters = queues > 0 && queues < workers && rate >= EASY_RATE * queues as f64;
    (matters && !nic.spreads_in_software).then(|| {
        format!(
            "{} has {queues} receive queue{} for {workers} workers, so no more than {queues} of \
             the CPUs did the receive work for {rate:.0} requests per second. If that kept them \
             busy, it limited the test. Use more queues if the device has them (ethtool -L), or \
             let the kernel spread the work (/sys/class/net/{}/queues/rx-*/rps_cpus)",
            nic.name,
            if queues == 1 { "" } else { "s" },
            nic.name
        )
    })
}

/// `usable` are the CPUs that this process may use.
fn distant_workers(
    nic: &Nic,
    workers: &[Option<CpuId>],
    topology: &Topology,
    usable: &CpuSet,
    is_layout_chosen: bool,
) -> Option<String> {
    let id = NumaDomainId(nic.numa_domain?);
    let is_distant = |cpu: &&CpuId| {
        let domain = topology.core_of(**cpu).and_then(|core| core.numa_domain);
        domain.is_some_and(|domain| domain != id)
    };
    let distant = workers.iter().flatten().filter(is_distant).count();
    let mut domains = topology.numa_domains().iter();
    let near = &domains.find(|domain| domain.id == id)?.cpus & usable;
    let cores = topology.cores().iter();
    let cores = cores
        .filter(|core| !(&core.cpus & &near).is_empty())
        .count();
    // Otherwise there is nothing better on one machine: two workers on the same
    // core would lose more than the distance costs. The other two cores are for
    // the timer thread and the coordinator.
    let would_fit = topology.knows_siblings() && workers.len() + 2 <= cores;
    (distant > 0 && would_fit).then(|| {
        let advice = match is_layout_chosen {
            true => format!("use its CPUs in --cpu-layout ({near})"),
            false => format!("start this program with numactl --cpunodebind={id} --membind={id}"),
        };
        format!(
            "{distant} of {} workers ran in another NUMA domain than {}, which is in domain \
             {id}. Every packet for them crosses between the domains. All would fit in that \
             one: {advice}",
            workers.len(),
            nic.name
        )
    })
}

fn wrong_cpu(nic: &Nic, workers: usize, (hits, misses): (u64, u64)) -> Option<String> {
    let reads = hits + misses;
    let matters = workers > MANY_WORKERS && reads >= ENOUGH_READS;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::fixture::Fixture;
    use netanvil_topology::testing::{self, cpus};
    use netanvil_types::TestConfig;

    /// A machine whose target is behind a device with two queues. The interrupt
    /// of one goes to CPU 0.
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
            timer: Some(CpuId(0)),
            workers: from(first_worker, workers),
            coordinator: None,
        };
        Watch::start(fixture.machine(), &layout)
    }

    /// One worker on each of so many CPUs.
    fn from(first: usize, count: usize) -> Vec<Option<CpuId>> {
        (first..first + count).map(|cpu| Some(CpuId(cpu))).collect()
    }

    /// What there is to say after 10 s.
    fn after(watch: &Watch, target: &str, rate: f64, received: (u64, u64)) -> Vec<String> {
        after_test_of(watch, &[target], rate, received)
    }

    fn after_test_of(
        watch: &Watch,
        targets: &[&str],
        rate: f64,
        received: (u64, u64),
    ) -> Vec<String> {
        let destinations = Destinations::of(&TestConfig {
            targets: targets.iter().map(|target| target.to_string()).collect(),
            ..Default::default()
        });
        let time = Duration::from_secs(10);
        watch.explain(destinations.as_ref(), rate, received, time, || {
            // It has no NUMA domain 1.
            (testing::Machine::simple(64).topology(), cpus("0-63"))
        })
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
    fn workers_belong_near_the_device_if_there_are_enough_cores() {
        let nic = |numa_domain| Nic {
            name: "eth0".into(),
            receive_queues: 2,
            spreads_in_software: false,
            numa_domain,
            interrupts: Vec::new(),
        };
        // Two NUMA domains with 16 cores each. CPUs n and n + 32 share one.
        let machine = testing::Machine {
            core: |cpu| cpu % 32,
            numa_domain: Some(|cpu| cpu % 32 / 16),
            ..testing::Machine::simple(64)
        };
        let topology = machine.topology();
        let all = cpus("0-63");
        let distant =
            |workers: &[_]| distant_workers(&nic(Some(1)), workers, &topology, &all, false);
        let warning = distant(&from(14, 14)).unwrap();
        for part in [
            "2 of 14 workers ran in another NUMA domain",
            "--cpunodebind=1",
        ] {
            assert!(warning.contains(part), "{warning}");
        }
        assert_eq!(distant(&from(16, 14)), None);
        // The second CPUs of the cores are just as near.
        assert_eq!(distant(&from(48, 14)), None);
        // They are no room for further workers, though.
        assert_eq!(distant(&from(14, 15)), None);
        // Not pinned.
        assert_eq!(distant(&[None]), None);

        let one = |nic, topology: &Topology, usable: &str| {
            distant_workers(&nic, &from(0, 1), topology, &cpus(usable), true)
        };
        // Who has chosen the CPUs has to choose others.
        let warning = one(nic(Some(1)), &topology, "0-63").unwrap();
        let expected = "use its CPUs in --cpu-layout (16-31,48-63)";
        assert!(warning.contains(expected), "{warning}");
        // Only two cores in the domain can be used.
        assert_eq!(one(nic(Some(1)), &topology, "0-17,48-49"), None);
        assert_eq!(one(nic(None), &topology, "0-63"), None);
        assert_eq!(one(nic(Some(2)), &topology, "0-63"), None);

        // It is not known where CPU 0 is, or which CPUs share a core.
        for (file, text) in [
            ("node/node0/cpulist", "1-15,33-47"),
            ("cpu/cpu5/topology/core_cpus_list", "?"),
        ] {
            let files = machine.write();
            files.write(&format!("devices/system/{file}"), text);
            assert_eq!(
                one(nic(Some(1)), &files.topology(&all), "0-63"),
                None,
                "{file}"
            );
        }
    }

    #[test]
    fn workers_far_from_the_device_are_found_with_the_topology() {
        // The device is in NUMA domain 1, which has cores 6 to 11 on this machine.
        let fixture = machine();
        let watch = start(&fixture, 1, 2);
        let destinations = Destinations::of(&TestConfig {
            targets: vec![FAR.into()],
            ..Default::default()
        });
        let time = Duration::from_secs(10);
        let epyc = || (testing::Machine::epyc_7451().topology(), cpus("0-95"));
        let warnings = watch.explain(destinations.as_ref(), 60_000.0, (0, 0), time, epyc);
        assert_only(&warnings, "2 of 2 workers ran in another NUMA");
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
        let about = |targets: &[&str]| after_test_of(&watch, targets, 200_000.0, (0, 0));
        assert!(about(&[FAR, "http://127.0.0.1/"]).is_empty());
        assert_eq!(about(&[FAR, "http://198.51.100.2/"]).len(), 1);

        fixture.write(
            "proc/net/route",
            "Iface Destination Gateway Flags RefCnt Use Metric Mask\n\
             eth0 00000000 010200C0 0003 0 0 0 00000000\n\
             eth1 0000000A 00000000 0001 0 0 0 000000FF\n",
        );
        fixture.write("sys/class/net/eth1/device/numa_node", "1\n");
        fixture.write("sys/class/net/eth1/queues/rx-0/rps_cpus", "0\n");
        assert_only(&about(&["http://10.1.2.3/"]), "eth1 has 1 receive queue");
        assert!(about(&[FAR, "http://10.1.2.3/"]).is_empty());
    }
}
