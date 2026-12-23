//! Adaptive control works the same on one node and on a cluster: the warmup
//! provides the baseline and is not part of the result, the rate grows as long
//! as nothing objects, and a signal from outside brings it down.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_distributed::{LeaderMetricsState, QueueConfig, ResultStore, TestQueue, TestStatus};
use netanvil_runner::Hooks;
use netanvil_test_servers::recording;
use netanvil_types::TestConfig;

const WARMUP: Duration = Duration::from_secs(3);
const WARMUP_RPS: f64 = 40.0;
/// Until then, which the leader sees a second later, the signal is far below its limit, and then far above.
const OVERLOADED_AFTER: Duration = Duration::from_secs(7);
const DURATION: Duration = Duration::from_secs(14);

fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The load that something outside reports, as a function of the time since the
/// first request for it.
#[derive(Clone, Default)]
struct Load(Arc<Mutex<Option<Instant>>>);

impl Load {
    fn now(&self) -> f64 {
        let start = *self.0.lock().unwrap().get_or_insert_with(Instant::now);
        match start.elapsed() < OVERLOADED_AFTER {
            true => 10.0,
            false => 1000.0,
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
    let rate = serde_json::json!({ "Adaptive": {
        "bounds": { "min_rps": 10.0, "max_rps": 1000.0 },
        "warmup": { "rps": WARMUP_RPS, "duration": WARMUP },
        "constraints": [
            // Far away, but without a baseline the rate would never grow.
            { "type": "Threshold", "id": "latency", "metric": "LatencyP50",
              "threshold_from_baseline": { "multiplier": 10_000.0 } },
            { "type": "Threshold", "id": "load", "metric": { "name": "load" },
              "threshold": 100.0 },
        ],
    }});
    TestConfig {
        targets: vec![format!("http://{target}/")],
        duration: DURATION,
        rate: serde_json::from_value(rate).unwrap(),
        warmup_duration: Some(WARMUP),
        num_cores: 1,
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

fn on_one_node(config: TestConfig, pushed: Option<Load>) -> Seen {
    let rates = Arc::new(Mutex::new(Vec::new()));
    let seen = rates.clone();
    let mut hooks =
        Hooks::new().on_progress(move |p| seen.lock().unwrap().push((p.elapsed, p.target_rps)));
    if let Some(load) = pushed {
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

fn on_a_cluster(config: TestConfig, pushed: Option<Load>) -> Seen {
    let agents = (0..2).map(|_| {
        let server = AgentServer::new("127.0.0.1:0", 1, None).unwrap();
        let addr = server.local_addr().unwrap().to_string();
        std::thread::spawn(move || server.run());
        addr
    });
    let queue_config = QueueConfig {
        workers: agents.collect(),
        tls: None,
        token: None,
        allow_unencrypted_target_key: false,
        external_metrics_url: None,
        external_metrics_field: None,
        agents: Default::default(),
        leader_metrics: LeaderMetricsState::new(),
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

    let id = queue.enqueue_config(config, "adaptive".into()).unwrap();
    let mut rates = Vec::new();
    let info = loop {
        let info = queue.get_info(&id).unwrap();
        if info.status.is_final() {
            break info;
        }
        if let Some(progress) = queue.get_progress(&id) {
            if let Some(load) = &pushed {
                queue.send_signal(&id, "load".into(), load.now());
            }
            rates.push((progress.elapsed, progress.target_rps));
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
        requests: result.total_requests,
        duration: Duration::from_secs_f64(result.duration_secs),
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
    let highest = between(WARMUP, OVERLOADED_AFTER + 4 * half);
    let highest = highest.into_iter().fold(0.0, f64::max);
    assert!(highest > 1.1 * WARMUP_RPS, "{place}, no growth: {rates:?}");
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

type Run = fn(TestConfig, Option<Load>) -> Seen;
const PLACES: [(&str, Run); 2] = [("one node", on_one_node), ("a cluster", on_a_cluster)];

#[test]
fn adaptive_control_with_a_pushed_signal() {
    let _alone = alone();
    for (place, run) in PLACES {
        let target = recording::http();
        let seen = run(config(&target.addr.to_string()), Some(Load::default()));
        check(place, &target, seen);
    }
}

#[test]
fn adaptive_control_with_a_polled_signal() {
    let _alone = alone();
    for (place, run) in PLACES {
        let target = recording::http();
        let polled = TestConfig {
            external_metrics_url: Some(Load::default().serve()),
            external_metrics_field: Some("load".into()),
            ..config(&target.addr.to_string())
        };
        check(place, &target, run(polled, None));
    }
}
