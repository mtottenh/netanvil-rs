//! Adaptive control works the same on one node and on a cluster: the warmup
//! provides the baseline and is not part of the result, the rate grows as long
//! as nothing objects, and a signal from outside brings it down.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use netanvil_agent::AgentServer;
use netanvil_certs::testing;
use netanvil_distributed::{LeaderMetricsState, QueueConfig, ResultStore, TestQueue, TestStatus};
use netanvil_runner::Hooks;
use netanvil_serve::{Kind, Port};
use netanvil_test_servers::recording;
use netanvil_types::parse::format_duration;
use netanvil_types::{MetricsSource, SignalName, TestConfig};

const WARMUP: Duration = Duration::from_secs(3);
const WARMUP_RPS: f64 = 40.0;
/// The rate has grown once it is higher than this. The load rises then.
const GROWN_RPS: f64 = 1.1 * WARMUP_RPS;
const DURATION: Duration = Duration::from_secs(18);

fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The load that something outside reports: far below its limit until the rate
/// has grown, and then far above.
#[derive(Clone, Default)]
struct Load(Arc<AtomicBool>);

impl Load {
    fn saw_rate(&self, rps: f64) {
        if rps > GROWN_RPS {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    fn now(&self) -> f64 {
        match self.0.load(Ordering::Relaxed) {
            true => 1000.0,
            false => 10.0,
        }
    }

    /// Serve it as `{"load": …}`.
    fn serve(self) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.read(&mut [0; 4096]);
                let body = format!("{{\"load\": {}}}", self.now());
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all((head + body.as_str()).as_bytes());
            }
        });
        url
    }
}

fn config(target: &str) -> TestConfig {
    let rate = serde_json::json!({ "type": "Adaptive",
        "bounds": { "min_rps": 10.0, "max_rps": 1000.0 },
        "warmup": { "rps": WARMUP_RPS, "duration": format_duration(WARMUP) },
        "constraints": [
            // Far away, but without a baseline the rate would never grow.
            { "type": "Threshold", "id": "latency", "metric": "LatencyP50",
              "threshold_from_baseline": { "multiplier": 10_000.0 } },
            { "type": "Threshold", "id": "load", "metric": { "name": "load" },
              "threshold": 100.0 },
        ],
    });
    TestConfig {
        targets: vec![format!("http://{target}/")],
        duration: DURATION,
        rate: serde_json::from_value(rate).unwrap(),
        warmup: Some(WARMUP),
        cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

/// Target rates with the time since the start of the test, and the number and
/// duration of the requests in the result.
struct Seen {
    rates: Vec<(Duration, f64)>,
    requests: u64,
    duration: Duration,
}

fn on_one_node(config: TestConfig, load: Load, push: bool) -> Seen {
    let rates = Arc::new(Mutex::new(Vec::new()));
    let seen = rates.clone();
    let watched = load.clone();
    let mut hooks = Hooks::new().on_progress(move |p| {
        watched.saw_rate(p.target_rps);
        seen.lock().unwrap().push((p.elapsed, p.target_rps));
    });
    if push {
        hooks = hooks.pushed_signals(move || vec![("load".into(), load.now())]);
    }
    let result = netanvil_runner::run(config, hooks).unwrap();
    let rates = rates.lock().unwrap().clone();
    Seen {
        rates,
        requests: result.total_requests,
        duration: result.duration,
    }
}

fn on_a_cluster(config: TestConfig, load: Load, push: bool) -> Seen {
    let agents = (0..2).map(|_| {
        let access = testing::access(Kind::Agent);
        let server = AgentServer::new("127.0.0.1:0", 1, None, access).unwrap();
        let addr = server.local_addr().unwrap().to_string();
        std::thread::spawn(move || server.run());
        addr
    });
    let tls = testing::client(Kind::Leader, Kind::Agent);
    let queue_config = QueueConfig {
        workers: agents.collect(),
        tls: tls.clone(),
        external_metrics: None,
        leader_metrics: LeaderMetricsState::new(tls),
    };
    let dir = tempfile::tempdir().unwrap();
    let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
    let scheduler = queue.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(scheduler.run_scheduler(queue_config));
    });

    let id = queue.enqueue_own(config).unwrap();
    let program = testing::machine().caller(Port::LeaderServer, Kind::Signal, "monitoring");
    let name: SignalName = "load".to_string().try_into().unwrap();
    let mut rates = Vec::new();
    let info = loop {
        let info = queue.get_info(&id).unwrap();
        if info.status.is_final() {
            break info;
        }
        if let Some(progress) = queue.get_progress(&id) {
            load.saw_rate(progress.target_rps);
            if push {
                let _ = queue.send_signal(&id, name.clone(), load.now(), &program);
            }
            rates.push((
                Duration::from_secs_f64(progress.elapsed_secs),
                progress.target_rps,
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
    let result = queue.get_result(&id).unwrap();
    rates.dedup();
    // The last report is about the time after the load.
    rates.retain(|(_, rate)| *rate > 0.0);
    Seen {
        rates,
        requests: result.figures.totals.total_requests,
        duration: Duration::from_secs_f64(result.figures.duration_secs.unwrap()),
    }
}

fn check(place: &str, target: &recording::Recording, seen: Seen) {
    let rates = &seen.rates;
    let between = |from: Duration, until: Duration| {
        let mut part = rates.clone();
        part.retain(|(t, _)| (from..until).contains(t));
        part.into_iter().map(|(_, rate)| rate).collect::<Vec<_>>()
    };
    let half = Duration::from_millis(500);
    let warmup = between(Duration::ZERO, WARMUP - half);
    assert!(!warmup.is_empty(), "{place}: {rates:?}");
    assert!(
        warmup.iter().all(|r| *r == WARMUP_RPS),
        "{place}: {rates:?}"
    );
    let highest = rates.iter().map(|(_, rate)| *rate).fold(0.0, f64::max);
    assert!(highest > GROWN_RPS, "{place}, no growth: {rates:?}");
    let last = rates.last().unwrap().1;
    assert!(last < 0.7 * highest, "{place}, no reaction: {rates:?}");

    let measured = DURATION - WARMUP;
    assert!(
        seen.duration.abs_diff(measured) < half,
        "{place}: {:?}",
        seen.duration
    );
    let warmup_requests = target.requests().len() as f64 - seen.requests as f64;
    let expected = WARMUP_RPS * WARMUP.as_secs_f64();
    assert!(
        (warmup_requests - expected).abs() < 0.1 * expected,
        "{place}: {warmup_requests} requests in the warmup"
    );
}

/// Whether to push the load, or else it is polled.
type Run = fn(TestConfig, Load, bool) -> Seen;
const PLACES: [(&str, Run); 2] = [("one node", on_one_node), ("a cluster", on_a_cluster)];

#[test]
fn adaptive_control_with_a_pushed_signal() {
    let _alone = alone();
    for (place, run) in PLACES {
        let target = recording::http();
        let seen = run(config(&target.addr.to_string()), Load::default(), true);
        check(place, &target, seen);
    }
}

#[test]
fn adaptive_control_with_a_polled_signal() {
    let _alone = alone();
    for (place, run) in PLACES {
        let target = recording::http();
        let load = Load::default();
        let polled = TestConfig {
            external_metrics: Some(MetricsSource {
                url: load.clone().serve(),
                field: "load".into(),
            }),
            ..config(&target.addr.to_string())
        };
        check(place, &target, run(polled, load, false));
    }
}
