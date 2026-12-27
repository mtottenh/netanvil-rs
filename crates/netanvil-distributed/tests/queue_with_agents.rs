//! The leader's test queue with real agents, whose tests send requests: what
//! depends on the load, on plugins or on what a target receives.
//!
//! What a leader does with its queue and its agents apart from that is tested in
//! `paused/`, with agents that send nothing, on a clock that the tests control.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_certs::testing;
use netanvil_distributed::{
    CancelResult, LeaderMetricsState, Question, QueueConfig, ResultStore, TestId, TestInfo,
    TestQueue, TestStatus,
};
use netanvil_proto::log::{Level, Log};
use netanvil_proto::watch::{self, Phase, State};
use netanvil_serve::{Caller, ClientTls, Kind, Port};
use netanvil_test_servers::recording::{self, Recording};
use netanvil_types::{
    HttpProtocolConfig, PluginConfig, PluginType, ProtocolConfig, RateConfig, ResponseSignalConfig,
    TestConfig,
};

/// Every test has a spinning timer thread at real-time priority. If there are few
/// CPUs, tests that ran at the same time would starve each other.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Start an agent that says it has `cores` cores and return its address.
fn start_agent(cores: usize) -> String {
    start_agent_with(None, cores, None)
}

fn start_agent_with(id: Option<&str>, cores: usize, log: Option<Arc<Log>>) -> String {
    let access = testing::access(Kind::Agent);
    let id = id.map(String::from);
    let mut server = AgentServer::new("127.0.0.1:0", cores, id, access).unwrap();
    log.into_iter().for_each(|log| server.set_log(log));
    let addr = server.local_addr().unwrap().to_string();
    std::thread::spawn(move || server.run());
    addr
}

/// Run the scheduler of a leader that uses these agents.
fn start_leader(agents: &[&str]) -> TestQueue {
    let dir = tempfile::tempdir().unwrap();
    let queue = open_queue(dir.path());
    // Kept until the process ends, like the thread.
    std::mem::forget(dir);
    run_scheduler(&queue, agents);
    queue
}

/// Somebody who may do everything there.
fn operator() -> Caller {
    testing::machine().caller(Port::LeaderServer, Kind::Operator, "ann")
}

fn open_queue(dir: &Path) -> TestQueue {
    TestQueue::new(ResultStore::open(dir, 10).unwrap())
}

fn run_scheduler(queue: &TestQueue, agents: &[&str]) {
    let (kill, _) = run_until_killed(queue, agents);
    // It is never sent.
    std::mem::forget(kill);
}

fn queue_config(agents: &[&str]) -> QueueConfig {
    let tls = testing::client(Kind::Leader, Kind::Agent);
    QueueConfig {
        workers: agents.iter().map(|a| a.to_string()).collect(),
        tls: tls.clone(),
        external_metrics: None,
        leader_metrics: LeaderMetricsState::new(tls),
    }
}

/// The scheduler ends like a process that is killed as soon as something is
/// sent: whatever it was doing is not finished.
fn run_until_killed(
    queue: &TestQueue,
    agents: &[&str],
) -> (
    tokio::sync::oneshot::Sender<()>,
    std::thread::JoinHandle<()>,
) {
    run_config_until_killed(queue, queue_config(agents))
}

fn run_config_until_killed(
    queue: &TestQueue,
    config: QueueConfig,
) -> (
    tokio::sync::oneshot::Sender<()>,
    std::thread::JoinHandle<()>,
) {
    let (kill, killed) = tokio::sync::oneshot::channel();
    let scheduler = queue.clone();
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            tokio::select! {
                _ = scheduler.run_scheduler(config) => {}
                _ = killed => {}
            }
        });
    });
    (kill, thread)
}

fn wait_for(queue: &TestQueue, id: &TestId) -> TestInfo {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let info = queue.get_info(id).unwrap();
        if info.status.is_final() {
            return info;
        }
        assert!(Instant::now() < deadline, "the test does not end");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn config(server: &Recording, rate: RateConfig) -> TestConfig {
    TestConfig {
        targets: vec![format!("http://{}/", server.addr)],
        duration: Duration::from_secs(5),
        rate,
        cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

/// Somebody else with the certificate of a leader.
fn another_client() -> reqwest::Client {
    let certificate = testing::client(Kind::Leader, Kind::Agent);
    let client = reqwest::Client::builder().use_preconfigured_tls((*certificate.config()).clone());
    client.no_proxy().build().unwrap()
}

fn state_of(agent: &str) -> String {
    let request = another_client().get(format!("https://{agent}/info"));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let info: serde_json::Value = rt
        .block_on(async { request.send().await?.json().await })
        .unwrap();
    info["state"].as_str().unwrap().to_lowercase()
}

/// Both shares are below the lowest rate that can be scheduled.
#[test]
fn agents_with_a_tiny_share_take_part() {
    let _alone = alone();
    let server = recording::http();
    let (a, b) = (start_agent(1), start_agent(1));
    let leader = start_leader(&[&a, &b]);
    let rate = RateConfig::Static {
        rps: netanvil_types::MIN_RPS,
    };
    let id = leader.enqueue_own(config(&server, rate)).unwrap();
    let info = wait_for(&leader, &id);
    assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
    let result = leader.get_result(&id).unwrap();
    assert_eq!(result.agents.unwrap().len(), 2);
    assert_eq!(result.figures.totals.total_requests, 0);
}

fn lua(source: String) -> Option<PluginConfig> {
    Some(PluginConfig {
        plugin_type: PluginType::Lua,
        source: source.into_bytes(),
        limits: Default::default(),
    })
}

/// Agents show the metrics of a test for some seconds after its end.
#[test]
fn a_test_does_not_contain_requests_of_the_previous_one() {
    let _alone = alone();
    let agent = start_agent(1);
    let leader = start_leader(&[&agent]);
    let (first, second) = (recording::http(), recording::http());
    let busy = config(&first, RateConfig::Static { rps: 400.0 });
    let calm = config(&second, RateConfig::Static { rps: 4.0 });
    let busy = leader.enqueue_own(busy).unwrap();
    let calm = leader.enqueue_own(calm).unwrap();
    assert_eq!(wait_for(&leader, &busy).status, TestStatus::Completed);
    assert!(
        leader
            .get_result(&busy)
            .unwrap()
            .figures
            .totals
            .total_requests
            > 1000
    );
    let mut looks = 0;
    while !leader.get_info(&calm).unwrap().status.is_final() {
        if let Some(progress) = leader.get_progress(&calm) {
            looks += 1;
            let total = progress.totals.total_requests;
            let rate = progress
                .window
                .map_or(0.0, |window| window.request_rate_rps);
            assert!(total <= 25 && rate < 20.0, "{total} at {rate} rps");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(looks > 10, "{looks}");
    let result = leader.get_result(&calm).unwrap();
    assert_eq!(
        result.figures.totals.total_requests,
        second.requests().len() as u64
    );
}

#[test]
fn loading_a_plugin_does_not_take_time_from_the_test() {
    let _alone = alone();
    let server = recording::http();
    let (a, b) = (start_agent(1), start_agent(1));
    let leader = start_leader(&[&a, &b]);
    // It is loaded twice: once to check it and then by the I/O worker. Only the
    // second time counts for being ready.
    let test = TestConfig {
        duration: Duration::from_secs(3),
        plugin: lua(format!(
            "local start = os.clock()
            while os.clock() - start < 2 do end
            function generate(ctx) return {{ url = 'http://{}/' }} end",
            server.addr
        )),
        ..config(&server, RateConfig::Static { rps: 50.0 })
    };
    let id = leader.enqueue_own(test).unwrap();
    let info = wait_for(&leader, &id);
    assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
    let result = leader.get_result(&id).unwrap();
    assert!(result.figures.totals.total_requests > 100, "{result:?}");
    let duration = result.figures.duration_secs.unwrap();
    assert!((2.9..4.0).contains(&duration), "{result:?}");
}

/// Each agent has only a part of the rate, so its own next request is due later
/// than the next one of the cluster.
#[test]
fn a_few_requests_have_the_rate_that_was_asked_for() {
    let _alone = alone();
    // Workers of one agent have their turns one after the other.
    for cores in [&[1, 1][..], &[1, 2, 3]] {
        let server = recording::http();
        let agents: Vec<_> = cores.iter().map(|&n| start_agent(n)).collect();
        let addrs: Vec<&str> = agents.iter().map(|a| a.as_str()).collect();
        let leader = start_leader(&addrs);
        let test = TestConfig {
            max_requests: Some(3),
            // As many as each agent has.
            cores: 0,
            ..config(&server, RateConfig::Static { rps: 2.0 })
        };
        let id = leader.enqueue_own(test).unwrap();
        let info = wait_for(&leader, &id);
        assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
        let result = leader.get_result(&id).unwrap();
        assert_eq!(result.figures.totals.total_requests, 3);
        // Until a fourth one would have been due, or longer if the last one was
        // late. This is judged by what the target has seen.
        let times = server.times();
        let seen = (times[2] - times[0]).as_secs_f64();
        let reported = result.figures.duration_secs.unwrap();
        assert!(reported > 1.49, "{cores:?}: {result:?}");
        assert!(
            (reported - seen.max(1.5)).abs() < 0.2,
            "{cores:?}: {seen} {result:?}"
        );
    }
}

#[test]
fn a_cancelled_test_keeps_its_result() {
    let _alone = alone();
    let server = recording::http();
    let (a, b) = (start_agent(1), start_agent(1));
    let leader = start_leader(&[&a, &b]);
    let long = TestConfig {
        duration: Duration::from_secs(300),
        ..config(&server, RateConfig::Static { rps: 50.0 })
    };
    let id = leader.enqueue_own(long).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while server.requests().len() < 50 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    for _ in 0..2 {
        let cancelled = leader.cancel(&id, &operator());
        assert_eq!(cancelled, Ok(CancelResult::Stopping));
    }
    let info = wait_for(&leader, &id);
    assert_eq!((info.status, info.error), (TestStatus::Cancelled, None));
    let sent = server.requests().len() as u64;
    let result = leader.get_result(&id).unwrap();
    // The second request ends the test at once: what the target has seen, but not
    // answered by then, is abandoned.
    let totals = &result.figures.totals;
    let (finished, abandoned) = (totals.total_requests, totals.abandoned_requests.unwrap());
    assert!(
        finished <= sent && sent <= finished + abandoned,
        "{sent} sent, {finished} finished, {abandoned} abandoned"
    );
    // This was not the test that somebody wanted to know about.
    let verdict = result.verdict.unwrap();
    assert!(verdict.criteria[0].met && !verdict.passed, "{verdict:?}");
    assert_eq!((state_of(&a), state_of(&b)), ("idle".into(), "idle".into()));
}

fn submitted(server: &Recording) -> TestConfig {
    serde_json::from_value(serde_json::json!({
        "targets": [format!("http://{}/", server.addr)],
        "duration": "1s",
        "cores": 1,
        "drain_timeout": "3s",
        "max_in_flight": 5,
        "rate": { "type": "Static", "rps": 50 },
    }))
    .unwrap()
}

/// They are nowhere on the disk, so the test cannot survive a restart.
#[test]
fn passwords_are_used_but_not_stored() {
    let _alone = alone();
    let server = recording::redis();
    let dir = tempfile::tempdir().unwrap();
    let with_password = || TestConfig {
        targets: vec![format!("redis://{}", server.addr)],
        protocol: serde_json::from_value(serde_json::json!({
            "type": "Redis", "password": "correct-horse", "command": "GET", "args": ["k"],
        }))
        .unwrap(),
        ..submitted(&server)
    };
    let queue = open_queue(dir.path());
    let ids =
        [with_password(), with_password()].map(|test| queue.enqueue(test, &operator()).unwrap());
    let stored = std::fs::read_dir(dir.path()).unwrap();
    let stored: Vec<_> = stored
        .filter_map(|file| std::fs::read_to_string(file.unwrap().path()).ok())
        .collect();
    assert!(stored.len() >= 2);
    assert!(!stored.iter().any(|text| text.contains("correct-horse")));
    drop(queue);

    let queue = open_queue(dir.path());
    let info = queue.get_info(&ids[0]).unwrap();
    assert_eq!(info.status, TestStatus::Failed);
    assert!(info.error.unwrap().contains("submit the test again"));

    // The answer of the API can be submitted by mistake.
    let returned = queue.get_entry(&ids[0]).unwrap().config;
    assert!(queue.enqueue(returned, &operator()).is_err());

    let id = queue.enqueue(with_password(), &operator()).unwrap();
    run_scheduler(&queue, &[&start_agent(1)]);
    let info = wait_for(&queue, &id);
    assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
    let sent = server.distinct().join("\n");
    assert!(sent.contains("correct-horse"), "{sent}");
    let path = dir.path().join(format!("{id}.json"));
    let entry = std::fs::read_to_string(path).unwrap();
    assert!(entry.contains("[not stored]") && !entry.contains("correct-horse"));
}

/// Serves `{"load": value}` and `x-load: value`, and counts the requests.
fn metrics_server(value: f64) -> (String, Arc<Mutex<u32>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let count = Arc::new(Mutex::new(0));
    let served = count.clone();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            let mut connection = connection.unwrap();
            let _ = connection.read(&mut [0; 4096]);
            *served.lock().unwrap() += 1;
            let body = format!("{{\"load\": {value}}}");
            let _ = write!(
                connection,
                "HTTP/1.1 200 OK\r\nx-load: {value}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, count)
}

/// The rate falls only if the controller sees the signal, and the URL is polled
/// once per interval only if the agents leave that to the leader.
#[test]
fn the_metrics_url_of_a_submitted_test_is_used() {
    let _alone = alone();
    let server = recording::http();
    let leader = start_leader(&[&start_agent(1), &start_agent(1)]);
    let (url, polls) = metrics_server(90.0);
    let mut test = serde_json::to_value(submitted(&server)).unwrap();
    test["duration"] = "10s".into();
    test["external_metrics"] = serde_json::json!({"url": url, "field": "load"});
    test["rate"] = serde_json::json!({
        "type": "Adaptive",
        "bounds": { "min_rps": 10.0, "max_rps": 100.0 },
        "initial_rps": 100.0,
        "constraints": [{ "type": "Threshold", "id": "load",
                          "metric": { "name": "load" }, "threshold": 50.0 }],
    });
    let id = leader
        .enqueue(serde_json::from_value(test).unwrap(), &operator())
        .unwrap();
    let info = wait_for(&leader, &id);
    assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
    let last_rate: f64 = leader
        .get_result(&id)
        .unwrap()
        .agents
        .unwrap()
        .iter()
        .map(|agent| agent.target_rps)
        .sum();
    assert!(last_rate < 90.0, "{last_rate}");
    assert_eq!(*polls.lock().unwrap(), 3);
}

#[test]
fn response_signals_and_throughput_reach_the_leader() {
    let _alone = alone();
    let (url, _) = metrics_server(90.0);
    let leader = start_leader(&[&start_agent(1), &start_agent(1)]);
    let rate = serde_json::json!({
        "type": "Adaptive",
        "bounds": { "min_rps": 10.0, "max_rps": 100.0 },
        "initial_rps": 50.0,
        "constraints": [{ "type": "Threshold", "id": "load",
                          "metric": { "name": "load" }, "threshold": 50.0 }],
    });
    let test = TestConfig {
        targets: vec![url.clone()],
        plugin: lua(format!(
            "function generate(ctx)
                return {{ method = 'POST', url = '{url}', body = 'hello' }}
            end"
        )),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            response_signal_headers: vec![ResponseSignalConfig {
                header: "x-load".into(),
                signal_name: Some("load".into()),
                aggregation: Default::default(),
            }],
            ..Default::default()
        }),
        ..config(&recording::http(), serde_json::from_value(rate).unwrap())
    };
    let id = leader.enqueue_own(test).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let window = loop {
        assert!(Instant::now() < deadline);
        match leader.get_progress(&id) {
            // Only if the controller has seen the signal.
            Some(progress) if progress.target_rps < 45.0 => break progress.window.unwrap(),
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    assert!(window.throughput_recv_mbps.unwrap() > 0.0);
    assert!(window.throughput_send_mbps.unwrap() > 0.0);
    assert_eq!(leader.cancel_own(&id), CancelResult::Stopping);
    wait_for(&leader, &id);
    let result = leader.get_result(&id).unwrap().figures;
    assert!(result.throughput_recv_mbps.unwrap() > 0.0);
    assert!(result.service_time_p99_ms > Some(0.0));
    assert!(result.latency_p99_ms >= result.latency_p50_ms);
}

/// From the first agent that gets ready to the last request, and the same that the
/// result says.
#[test]
fn whoever_watches_a_test_sees_what_its_agents_do() {
    let _alone = alone();
    let server = recording::http();
    let logs = [(); 2].map(|()| Arc::new(Log::new(100)));
    let [one, two] = &logs;
    let agents = [
        start_agent_with(Some("one"), 1, Some(one.clone())),
        start_agent_with(Some("two"), 1, Some(two.clone())),
    ];
    one.write(Level::Info, None, "long ago".into());
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(Log::new(1_000));
    let leader = open_queue(dir.path()).for_watchers(log.clone());
    run_scheduler(&leader, &[&agents[0], &agents[1]]);
    let test = TestConfig {
        duration: Duration::from_secs(7),
        warmup: Some(Duration::from_secs(1)),
        ..config(&server, RateConfig::Static { rps: 300.0 })
    };
    let id = leader.enqueue_own(test).unwrap();

    let mut question = Question {
        agent: Some("two".into()),
        lines_after: Some(0),
        ..Default::default()
    };
    let (mut about, mut snapshots, mut lines) = (None, Vec::new(), Vec::new());
    let mut was_held = false;
    let info = loop {
        let (info, news) = leader.look(&id, &question).unwrap();
        if let Some((number, new)) = news.about {
            (question.about, about) = (number, Some(new));
        }
        question.after = news.snapshots.last().map_or(question.after, |s| s.number);
        question.lines_after = news
            .lines
            .last()
            .map_or(question.lines_after, |l| Some(l.number));
        snapshots.extend(news.snapshots);
        lines.extend(news.lines);
        let last: Option<&watch::Snapshot> = snapshots.last();
        if last.is_some_and(|last| last.at > 2.5) && !was_held {
            two.write(Level::Warn, None, "something is odd".into());
            leader.send_hold(&id, 100.0, &operator()).unwrap();
            was_held = true;
        }
        if info.status.is_final() {
            break info;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
    let result = leader.get_result(&id).unwrap();

    let about = about.unwrap();
    assert_eq!(about.nodes.keys().collect::<Vec<_>>(), ["one", "two"]);
    assert_eq!(about.nodes["two"].address, agents[1]);
    let mut phases: Vec<_> = snapshots.iter().map(|now| now.phase).collect();
    phases.dedup();
    let expected = [
        Phase::Preparing,
        Phase::Warmup,
        Phase::Running,
        Phase::Draining,
        Phase::Finished,
    ];
    assert_eq!(phases, expected);
    let end = snapshots.last().unwrap();
    assert_eq!(end.nodes[1].state, State::Finished);
    assert!(end.figures.failed.is_some() && end.figures.done.is_none());
    let measured: Vec<_> = snapshots
        .iter()
        .filter(|now| now.figures.done.is_some())
        .collect();
    // Each time, there are those until the second before.
    assert!(measured.len() >= 5, "{}", measured.len());
    for now in &measured {
        let sum = |of: fn(&watch::Figures) -> Option<f64>| {
            now.nodes
                .iter()
                .map(|node| of(&node.figures).unwrap())
                .sum::<f64>()
        };
        for of in [|f: &watch::Figures| f.asked, |f: &watch::Figures| f.done] {
            let (whole, parts) = (of(&now.figures).unwrap(), sum(of));
            assert!((whole - parts).abs() < 1.0, "{whole} of {parts}");
        }
        assert!(now.figures.response.p99 >= now.figures.service.p50);
        assert!(now.lag < 2.5, "{} s", now.lag);
        assert_eq!(now.nodes[1].state, State::Running);
        // Only one of them is shown.
        assert_eq!(
            now.nodes[0]
                .threads
                .iter()
                .filter(|t| t.cause.is_none())
                .count(),
            0
        );
    }
    let asked: Vec<_> = measured
        .iter()
        .map(|now| now.figures.asked.unwrap())
        .collect();
    assert!((asked[0] - 300.0).abs() < 3.0, "{asked:?}");
    // It was told to do so after three seconds, and did after the next.
    let last = measured.last().unwrap();
    assert!(asked.last().unwrap() < &290.0, "{asked:?}");
    assert_eq!(last.held, Some(100.0));
    assert!(last.nodes[1].threads.len() >= 2, "{:?}", last.nodes[1]);
    let done: f64 = measured
        .iter()
        .map(|now| now.figures.done.unwrap() * now.interval)
        .sum();
    // The first second is not part of the result.
    let all = result.figures.totals.total_requests as f64 + 300.0;
    // The windows of the two can have different lengths, and the longer one counts for both.
    assert!(done <= all * 2.0 && done > 0.6 * all, "{done} of {all}");

    let said = |node: Option<&str>, text: &str| {
        let mut lines = lines.iter();
        lines.any(|line| line.node.as_deref() == node && line.text.contains(text))
    };
    assert!(said(Some("two"), "something is odd"), "{lines:?}");
    assert!(!said(Some("one"), "long ago"), "{lines:?}");
}

/// Otherwise, they would wait for ever.
#[test]
fn whoever_watches_a_test_that_cannot_start_gets_to_know_it() {
    let dir = tempfile::tempdir().unwrap();
    let leader = open_queue(dir.path()).for_watchers(Arc::new(Log::new(10)));
    let test = config(&recording::http(), RateConfig::Static { rps: 1.0 });
    let id = leader.enqueue_own(test).unwrap();
    let (info, news) = leader.look(&id, &Question::default()).unwrap();
    assert_eq!(info.status, TestStatus::Queued);
    assert!(news.snapshots.is_empty() && news.about.is_none());
    run_scheduler(&leader, &["127.0.0.1:1"]);
    wait_for(&leader, &id);
    let (info, news) = leader.look(&id, &Question::default()).unwrap();
    assert_eq!(info.status, TestStatus::Failed);
    assert!(info.error.unwrap().contains("127.0.0.1:1"));
    let phases: Vec<_> = news.snapshots.iter().map(|now| now.phase).collect();
    assert_eq!(phases, [Phase::Finished]);
}

/// Whoever presses a key twice, or whose answer got lost, must not lose requests.
#[test]
fn a_test_can_be_told_to_stop_as_often_as_one_likes() {
    let _alone = alone();
    let server = recording::http_after(Duration::from_secs(60));
    let leader = start_leader(&[&start_agent(1)]);
    let test = TestConfig {
        duration: Duration::from_secs(30),
        ..config(&server, RateConfig::Static { rps: 20.0 })
    };
    let id = leader.enqueue_own(test).unwrap();
    while server.requests().is_empty() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let stop = |now| leader.stop(&id, now, &operator()).unwrap();
    assert_eq!(stop(false), CancelResult::Stopping);
    for _ in 0..10 {
        // It has understood the first time.
        assert_eq!(stop(false), CancelResult::OnlyWaiting);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(leader.get_info(&id).unwrap().status, TestStatus::Running);
    }
    let begin = Instant::now();
    assert_eq!(stop(true), CancelResult::Stopping);
    let info = wait_for(&leader, &id);
    assert_eq!(info.status, TestStatus::Cancelled, "{:?}", info.error);
    // Without waiting for any request.
    assert!(begin.elapsed() < Duration::from_secs(15));
    let done = CancelResult::AlreadyDone(TestStatus::Cancelled);
    assert_eq!(stop(true), done);
}

/// Somebody has a copy of the key of this leader. To the agent they are the same, but not
/// to the leader. Whether it runs at that time or not makes no difference.
#[test]
fn a_leader_notices_that_somebody_else_uses_its_certificate() {
    let _alone = alone();
    let server = recording::http();
    let (agent, dir) = (start_agent(1), tempfile::tempdir().unwrap());
    let thief = open_queue(&dir.path().join("thief"));
    run_scheduler(&thief, &[&agent]);
    let run = |queue: &TestQueue| {
        let id = queue.enqueue(submitted(&server), &operator()).unwrap();
        let info = wait_for(queue, &id);
        assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
        let mut agents = queue.get_result(&id).unwrap().agents.unwrap();
        // Others are about the limits of the machine.
        let mut warnings = agents.remove(0).figures.warnings;
        warnings.retain(|warning| warning.contains("last used"));
        (id, warnings)
    };
    let open = || {
        let config = queue_config(&[&agent]);
        (
            open_queue(dir.path()),
            config.leader_metrics.clone(),
            config,
        )
    };
    let assert_about = |warnings: &[String], test: &TestId| {
        let [warning] = warnings else {
            panic!("{warnings:?}");
        };
        for part in [
            "from 127.0.0.1",
            &format!("test {test} of leader"),
            "which did not start that test at that time",
        ] {
            assert!(warning.contains(part), "{part}: {warning}");
        }
    };

    let (queue, metrics, config) = open();
    let (kill, daemon) = run_config_until_killed(&queue, config);
    let uses = |metrics: &LeaderMetricsState| {
        let agents = metrics.agents().lock().unwrap();
        agents.iter().map(|agent| agent.unknown_uses).sum::<u64>()
    };
    let (_, first) = run(&queue);
    // Its own tests are no reason for a warning.
    let (_, second) = run(&queue);
    assert_eq!([first, second].concat(), Vec::<String>::new());
    assert_eq!(uses(&metrics), 0);
    let (stolen, _) = run(&thief);
    let (_, warnings) = run(&queue);
    assert_about(&warnings, &stolen);
    assert_eq!(uses(&metrics), 1);
    // Once is enough.
    assert_eq!(run(&queue).1, Vec::<String>::new());
    assert_eq!(uses(&metrics), 1);

    kill.send(()).unwrap();
    daemon.join().unwrap();
    drop(queue);
    let look = || {
        let (queue, metrics, config) = open();
        let (kill, daemon) = run_config_until_killed(&queue, config);
        let deadline = Instant::now() + Duration::from_secs(30);
        let found = loop {
            assert!(Instant::now() < deadline, "the agent does not answer");
            if let [agent] = &metrics.agents().lock().unwrap()[..] {
                let warnings: Vec<_> = agent.warnings().map(String::from).collect();
                break (warnings, agent.unknown_uses);
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        kill.send(()).unwrap();
        daemon.join().unwrap();
        found
    };
    assert_eq!(look(), (vec![], 0));
    let (stolen, _) = run(&thief);
    let (warnings, uses) = look();
    assert_about(&warnings, &stolen);
    assert_eq!(uses, 1);
}
