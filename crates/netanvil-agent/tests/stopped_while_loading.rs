//! Tests that stop or give up a test while its plugin loads. Whatever is left
//! loading counts for every agent of the process, which refuses other tests if
//! it takes long, as it can on a busy machine. So these tests are a program of
//! their own, run one at a time, and each waits until the engine counts no
//! thread that was left behind.

mod running;

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use netanvil_proto::cluster::{PrepareRequest, TestRef, PROTOCOL_VERSION, RELEASE};
use netanvil_test_servers::recording::{self, Recording};
use netanvil_types::{ProtocolConfig, TestConfig};
use running::{config, lua, new_server, wait_until, Agent};
use serde_json::json;

/// Held while a test runs.
struct Alone(#[allow(dead_code, reason = "held for its Drop")] MutexGuard<'static, ()>);

fn alone() -> Alone {
    static LOCK: Mutex<()> = Mutex::new(());
    Alone(LOCK.lock().unwrap_or_else(|e| e.into_inner()))
}

impl Drop for Alone {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            wait_until("no thread is left", || {
                netanvil_core::leftover_threads(Duration::ZERO) == 0
            });
        }
    }
}

/// A test whose plugin takes `seconds` of CPU time to load.
fn slow_plugin(server: &Recording, seconds: f64) -> TestConfig {
    let script = format!(
        "local start = os.clock()
        while os.clock() - start < {seconds} do end
        function generate(ctx) return {{ url = 'http://{}/' }} end",
        server.addr
    );
    TestConfig {
        plugin: lua(&script),
        ..config("http", server, ProtocolConfig::default())
    }
}

/// A test whose plugin takes `seconds` of wall clock time to load, or up to one
/// second less, however busy the machine is.
fn slow_to_load(server: &Recording, seconds: u64) -> TestConfig {
    let script = format!(
        "local start = os.time()
        while os.time() - start < {seconds} do end
        function generate(ctx) return {{ url = 'http://{}/' }} end",
        server.addr
    );
    let mut plugin = lua(&script).unwrap();
    // The longest that an agent allows.
    plugin.limits.load_timeout = Duration::from_millis(30_000);
    TestConfig {
        plugin: Some(plugin),
        ..config("http", server, ProtocolConfig::default())
    }
}

/// The agent has to answer its leader whatever the plugins do.
#[test]
#[cfg(target_os = "linux")]
fn the_agent_has_more_priority_than_a_plugin_that_loads() {
    let _alone = alone();
    // The nice value of a thread of this process.
    let nice = |stat: &std::path::Path| -> Option<i32> {
        let stat = std::fs::read_to_string(stat).ok()?;
        stat.rsplit_once(") ")?.1.split(' ').nth(16)?.parse().ok()
    };
    let ordinary = nice("/proc/thread-self/stat".as_ref()).unwrap();
    let (task_tx, task_rx) = flume::bounded(1);
    let tell_task = move || {
        let task = std::fs::read_link("/proc/thread-self").unwrap();
        task_tx.send(task).unwrap();
    };
    let agent = Agent::serve_after(tell_task, new_server(1));
    let target = recording::http();
    std::thread::scope(|scope| {
        scope.spawn(|| agent.start_test(&slow_to_load(&target, 4)));
        wait_until("the test is loading", || !agent.is_idle());
        // Several tests of this process may load a plugin at the same time.
        let mut loading = Vec::new();
        wait_until("the plugin is loading", || {
            loading.clear();
            for task in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
                let name = std::fs::read_to_string(task.path().join("comm"));
                if name.is_ok_and(|name| "netanvil-agent-test".starts_with(name.trim())) {
                    loading.extend(nice(&task.path().join("stat")));
                }
            }
            loading.contains(&ordinary)
        });
        let task = std::path::Path::new("/proc").join(task_rx.recv().unwrap());
        let of_agent = nice(&task.join("stat")).unwrap();
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let rights = status.lines().find_map(|l| l.strip_prefix("CapEff:"));
        let rights = u64::from_str_radix(rights.unwrap().trim(), 16).unwrap();
        const CAP_SYS_NICE: u64 = 1 << 23;
        if rights & CAP_SYS_NICE != 0 {
            assert!(of_agent < ordinary, "{of_agent}, {ordinary}");
        } else {
            eprintln!("no right to raise the priority");
        }
        assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
    });
}

/// One thread that is still loading for an abandoned test is tolerated. With
/// two, the next test of a leader waits until one has ended.
#[test]
fn a_new_test_waits_for_the_threads_of_abandoned_ones() {
    let _alone = alone();
    let agent = Agent::start();
    let target = recording::http();
    let slow = slow_to_load(&target, 4);
    let next = recording::http();
    let next = config("http", &next, ProtocolConfig::default());
    let request = PrepareRequest {
        protocol_version: PROTOCOL_VERSION,
        release: RELEASE.into(),
        test: TestRef {
            test_id: "test".into(),
            leader_id: "leader".into(),
        },
        lease_ms: 5000,
        planned_load: next.planned_load(),
        config: next,
    };
    std::thread::scope(|scope| {
        for _ in 0..2 {
            // Answered only when the loading is over.
            scope.spawn(|| agent.start_test(&slow));
            wait_until("the test is loading", || !agent.is_idle());
            assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
        }
        let reply = agent.send("POST", "/cluster/prepare", &request);
        assert_eq!(reply, (200, "".into()));
    });
    assert!(target.requests().is_empty());
}

#[test]
fn a_test_whose_client_went_away_never_runs() {
    let _alone = alone();
    let agent = Agent::start();
    let target = recording::http();
    let impatient = agent
        .client
        .post(format!("{}/test/start", agent.url))
        .timeout(Duration::from_millis(300))
        .json(&slow_plugin(&target, 1.5))
        .send();
    assert!(impatient.unwrap_err().is_timeout());
    wait_until("the agent notices", || agent.is_idle());
    // Longer than the rest of the loading.
    std::thread::sleep(Duration::from_secs(2));
    assert!(agent.is_idle());
    assert!(target.requests().is_empty());
}
