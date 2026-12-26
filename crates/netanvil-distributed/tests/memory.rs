//! What a request costs a leader in memory, whatever is in it.
//!
//! In a binary of its own because it replaces the allocator, and with a single test
//! because it counts what all threads have.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

use netanvil_certs::testing;
use netanvil_distributed::leader_api::{self, LeaderApiState};
use netanvil_distributed::{AgentStatus, LeaderMetricsState, ResultStore, TestQueue};
use netanvil_proto::live::{LiveAgent, LiveView};
use netanvil_serve::{Access, ClientTls, Kind, Port, Service};

static HELD: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);

/// Knows how much there is, and how much there was at most.
struct Counting;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn count(more: usize, less: usize) {
    let held = HELD.fetch_add(more, Relaxed) + more;
    HELD.fetch_sub(less, Relaxed);
    MOST.fetch_max(held - less, Relaxed);
}

// SAFETY: everything is left to `System`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size(), 0);
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size(), 0);
        System.alloc_zeroed(layout)
    }

    unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
        count(0, layout.size());
        System.dealloc(memory, layout)
    }

    unsafe fn realloc(&self, memory: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size, layout.size());
        System.realloc(memory, layout, size)
    }
}

fn start_leader(dir: &std::path::Path, access: Access) -> (String, LeaderMetricsState) {
    let shown = LeaderMetricsState::new(testing::client(Kind::Leader, Kind::Agent));
    let state = Arc::new(LeaderApiState {
        queue: TestQueue::new(ResultStore::open(dir, 100).unwrap()),
        leader_metrics: shown.clone(),
    });
    let service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
    let addr = service.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(leader_api::serve(service, state)).unwrap();
    });
    (addr, shown)
}

/// The memory of this process, in bytes. Not all of it has to be in use.
fn resident() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with("VmRSS:"));
    let kb = line.unwrap().split_whitespace().nth(1).unwrap();
    kb.parse::<usize>().unwrap() * 1024
}

/// The answer to a test.
fn submit(addr: &str, client: &dyn ClientTls, body: &str) -> String {
    let mut stream = testing::connect(addr, client, Duration::from_secs(60));
    let head = format!(
        "POST /tests HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Connection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body.as_bytes()).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    answer
}

/// Ask for something, and do not read the answer yet.
fn ask(addr: &str, client: &dyn ClientTls, path: &str) -> impl Read {
    let mut stream = testing::connect(addr, client, Duration::from_secs(60));
    let head = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    stream
}

/// Beside the body itself. A value takes up to 150 bytes until it is a part of a test.
const LIMIT: usize = 300 << 20;

fn begin() -> usize {
    let held = HELD.load(Relaxed);
    MOST.store(held, Relaxed);
    held
}

/// How much more there was since then.
fn most(begun: usize) -> usize {
    MOST.load(Relaxed).saturating_sub(begun)
}

/// Small values can take sixty times the memory of their text.
#[test]
fn nothing_that_clients_do_takes_more_memory_than_there_is_for_it() {
    let (dir, machine) = (tempfile::tempdir().unwrap(), testing::machine());
    let (addr, shown) = start_leader(dir.path(), machine.access(Kind::Server));
    let of_kind = |kind, name: &str| {
        let somebody = machine.somebody(Port::LeaderServer, kind, name);
        somebody.0 as Arc<dyn ClientTls>
    };
    let client = |name| of_kind(Kind::Operator, name);
    let ann = client("ann");
    let list = |item: &str, count: usize| vec![item; count].join(",");
    let deep = "[".repeat(100) + &"]".repeat(100);
    let steps: Vec<_> = (0..600_000).map(|i| format!(r#"["{i}s",1]"#)).collect();
    let steps = steps.join(",");
    let test = |fields: String| {
        let target = r#""targets": ["http://127.0.0.1:1/"]"#;
        format!(r#"{{"duration": "1s", {target}, {fields}}}"#)
    };
    let with = |field: &str, items: String| {
        let rate = r#""rate": {"type": "Static", "rps": 1.0}"#;
        test(format!(r#"{rate}, "{field}": [{items}]"#))
    };
    let rate = |kind: &str, field: &str, items: String| {
        test(format!(
            r#""rate": {{"type": "{kind}", "{field}": [{items}]}}"#
        ))
    };
    let mut accepted = Vec::new();
    let small_objects = rate("Static", "x", list(r#"{"a":0}"#, 900_000));
    for (what, body, expected) in [
        ("not a field", with("x", list(r#"{"a":0}"#, 900_000)), "400"),
        ("small objects", small_objects.clone(), "400"),
        (
            "deep lists",
            rate("Static", "x", list(&deep, 19_000)),
            "400",
        ),
        (
            "too many deep lists",
            rate("Static", "x", list(&deep, 100_000)),
            "413",
        ),
        ("steps", rate("Step", "steps", steps.clone()), "200"),
        (
            "steps with a mistake",
            rate("Step", "steps", steps + ",[1]"),
            "400",
        ),
        (
            "headers",
            with("headers", list(r#"["a","b"]"#, 600_000)),
            "400",
        ),
    ] {
        let begun = begin();
        let answer = submit(&addr, &*ann, &body);
        assert_eq!(&answer[9..12], expected, "{what}: {answer:.1000}");
        assert!(most(begun) < LIMIT, "{what}: {} MB", most(begun) >> 20);
        if expected == "200" {
            let (_, id) = answer.split_once(r#""id":""#).unwrap();
            accepted.extend(id.split('"').next().map(String::from));
        }
    }

    // They are worked on by several threads, but one after the other.
    let before = resident();
    let clients = ["ann", "bob", "carl", "dora"].map(client);
    std::thread::scope(|scope| {
        for client in &clients {
            let submit = || submit(&addr, &**client, &small_objects);
            scope.spawn(move || assert_eq!(&submit()[9..12], "400"));
        }
    });
    let kept = resident().saturating_sub(before);
    assert!(kept < LIMIT / 3, "{} MB", kept >> 20);

    // The same for those who look at a test with many parts, whatever they may see of it.
    let path = format!("/tests/{}", accepted[0]);
    let viewers = ["eve", "fred", "gina", "hans"].map(|name| of_kind(Kind::Viewer, name));
    for clients in [&clients, &viewers] {
        let (begun, before) = (begin(), resident());
        std::thread::scope(|scope| {
            for client in clients {
                scope.spawn(|| {
                    for _ in 0..2 {
                        let mut answer = Vec::new();
                        let read = ask(&addr, &**client, &path).read_to_end(&mut answer);
                        assert!(read.is_ok() && answer.starts_with(b"HTTP/1.1 200 "));
                    }
                });
            }
        });
        assert!(most(begun) < LIMIT, "{} MB", most(begun) >> 20);
        let kept = resident().saturating_sub(before);
        assert!(kept < LIMIT / 3, "{} MB", kept >> 20);
    }

    // Whatever there is to look at, and whoever leaves it unread.
    let said = "x".repeat(500);
    let agents = (0..20_000).map(|i| AgentStatus {
        error: Some(said.clone()),
        last_seen: Some(std::time::SystemTime::now()),
        ..AgentStatus::unknown(&format!("10.0.0.1:{i}"))
    });
    *shown.agents().lock().unwrap() = agents.collect();
    let live = (0..20_000).map(|i| LiveAgent {
        id: format!("agent-{i}"),
        window: Some(Default::default()),
        ..Default::default()
    });
    shown.update(&LiveView {
        agents: Some(live.collect()),
        ..Default::default()
    });
    for route in leader_api::route_list() {
        if route.method.as_str() != "GET" {
            continue;
        }
        let path = route.path.replace("{id}", &accepted[0]);
        let begun = begin();
        let unread: Vec<_> = (0..24).map(|_| ask(&addr, &*ann, &path)).collect();
        // There is no sign of a leader that has nothing more to do.
        std::thread::sleep(Duration::from_secs(3));
        // A stored test has to be read again for each answer.
        assert!(most(begun) < LIMIT / 2, "{path}: {} MB", most(begun) >> 20);
        drop(unread);
    }
}
