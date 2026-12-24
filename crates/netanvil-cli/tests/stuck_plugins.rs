//! A plugin on an agent that cannot be interrupted. This file has a single test,
//! because nothing is interrupted any more in its process.

mod common;

use std::process::Command;

use common::OutputInTime;
use netanvil_agent::AgentServer;
use netanvil_certs::testing::machine;
use netanvil_serve::Kind;
use netanvil_test_servers::recording;
use serde_json::Value;

#[test]
fn a_test_whose_plugin_does_not_stop_has_a_result_but_does_not_pass() {
    netanvil_plugin::watchdog::set_interrupting(false);
    let access = machine().access(Kind::Agent);
    let agent = AgentServer::new("127.0.0.1:0", 1, None, access).unwrap();
    let workers = agent.local_addr().unwrap().to_string();
    std::thread::spawn(move || agent.run());
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("stuck.lua");
    let server = recording::http();
    let script = format!(
        "local calls = 0
        function generate(ctx)
            calls = calls + 1
            while calls == 30 do end
            return {{ url = 'http://{}/' }}
        end",
        server.addr
    );
    std::fs::write(&plugin, script).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(["leader", "--workers", &workers, "--plugin"])
        .arg(&plugin)
        .args(["--rps", "20", "--duration", "3s", "--output", "json"])
        // How long everybody waits for the thread.
        .args(["--drain-timeout", "0s", "--plugin-load-timeout", "2s"])
        .env("NETANVIL_CERTS", machine().dir().path())
        .env("RUST_LOG", "off")
        .output_in_time()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let error = result["error"].as_str().unwrap();
    assert!(error.contains("1 threads did not stop"), "{error}");
    assert_eq!(result["verdict"]["passed"], false, "{result}");
    assert!(result["total_requests"].as_u64() > Some(0), "{result}");
    assert!(result["abandoned_requests"].as_u64() > Some(0), "{result}");
}
