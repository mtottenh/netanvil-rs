//! Runs an example plugin with the real binary against a recording server.

use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, MutexGuard};

use netanvil_test_servers::recording::{self, Recording};
use serde_json::Value;

use crate::common::OutputInTime;

/// The token that the second server hands out.
const AUTHORIZATION: &str = "\nauthorization: bearer t0ken";

/// Runs of the program pin their timer threads to the same CPU.
pub fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn repository() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Send `count` requests with the plugin, and return what has arrived.
pub fn run(plugin: &Path, server: &Recording, count: usize) -> Vec<String> {
    let url = format!("http://{}", server.addr);
    let output = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(["test", "--url", &url, "--plugin"])
        .arg(plugin)
        // One core, so that the requests are numbered without gaps.
        .args(["--cores", "1", "--rps", "100", "--duration", "60s"])
        .args(["--max-requests", &count.to_string(), "--output", "json"])
        .output_in_time()
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    let result: Value = serde_json::from_slice(&output.stdout).expect("a JSON result");
    assert_eq!(result["total_requests"], count, "{result}\n{log}");
    assert_eq!(result["total_errors"], 0, "{result}\n{log}");
    assert_eq!(result["generator_errors"], 0, "{result}\n{log}");
    let requests = server.sorted();
    assert_eq!(requests.len(), count, "{log}");
    requests
}

/// What the first `count` requests of the shop plugins are, without a token.
fn shop_requests(count: usize) -> Vec<String> {
    let mut requests: Vec<String> = (0..count)
        .map(|id| {
            let (user, item) = (id % 1000, id % 50);
            if id % 10 == 9 {
                let body = format!(r#"{{"user":{user},"item":{item}}}"#);
                format!(
                    "POST /orders HTTP/1.1\ncontent-length: {}\ncontent-type: application/json\
                     \nx-user: user-{user} {body}",
                    body.len()
                )
            } else {
                format!("GET /items/{item} HTTP/1.1\ncontent-length: 0\nx-user: user-{user}")
            }
        })
        .collect();
    requests.sort();
    requests
}

/// Both guides build the same plugin.
pub fn check_shop(plugin: &Path) {
    let _alone = alone();
    let count = 100;

    let server = recording::http_with_headers();
    assert_eq!(run(plugin, &server, count), shop_requests(count));

    // With a server that hands out a token, on_response() picks it up, and
    // later requests carry it. Which ones depends on when responses arrive.
    let server = recording::http_issuing("X-Session-Token: t0ken");
    let requests = run(plugin, &server, count);
    let with_token = requests
        .iter()
        .filter(|r| r.contains(AUTHORIZATION))
        .count();
    assert!(with_token > 0, "no request has the token: {requests:#?}");
    let mut without: Vec<_> = requests
        .iter()
        .map(|r| r.replacen(AUTHORIZATION, "", 1))
        .collect();
    without.sort();
    assert_eq!(without, shop_requests(count));
}
