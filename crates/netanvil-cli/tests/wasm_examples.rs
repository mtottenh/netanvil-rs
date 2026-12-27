//! Builds the WASM plugins of the repository and runs them. Needs the target
//! wasm32-wasip1, so it is only built with the feature `wasm-examples`:
//!
//!     cargo test -p netanvil-cli --features wasm-examples --test wasm_examples

mod common;
mod shop;

use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use netanvil_plugin::{compile_wasm_module, WasmGenerator};
use netanvil_test_servers::recording;
use netanvil_types::{
    ExecutionResult, HttpRequestSpec, RequestContext, RequestGenerator, TimingBreakdown,
};

/// Build the crate in this directory of the repository as it is committed:
/// with its lock file. Returns the module. Warnings are not errors here, as these
/// tests also run with releases of Rust that are newer than the plugins: the
/// job `clippy` of the CI refuses them, with its fixed release.
fn build(directory: &str, module: &str) -> PathBuf {
    let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("wasm");
    let status = Command::new(env!("CARGO"))
        .args([
            "build",
            "--locked",
            "--release",
            "--target",
            "wasm32-wasip1",
        ])
        .arg("--manifest-path")
        .arg(shop::repository().join(directory).join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir)
        // The flags of this build are not those of the plugins.
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env("RUSTFLAGS", "")
        .status()
        .unwrap();
    assert!(
        status.success(),
        "{directory} does not build. If the target is missing: rustup target add wasm32-wasip1"
    );
    target_dir
        .join("wasm32-wasip1/release")
        .join(format!("{module}.wasm"))
}

#[test]
fn the_wasm_shop_sends_what_the_guide_says() {
    shop::check_shop(&build("examples/wasm-plugin", "shop_plugin"));
}

#[test]
fn orders_are_signed() {
    let plugin = build("examples/wasm-plugin-hmac", "signed_requests_plugin");
    let _alone = shop::alone();
    let server = recording::http_with_headers();
    let requests = shop::run(&plugin, &server, 20);

    // Another implementation of HMAC than the one of the plugin.
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"example-signing-key");
    let mut expected: Vec<String> = (0..20)
        .map(|id| {
            let body = format!(r#"{{"order":{id}}}"#);
            let tag = ring::hmac::sign(&key, body.as_bytes());
            let signature: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();
            format!(
                "POST /orders HTTP/1.1\ncontent-length: {}\ncontent-type: application/json\
                 \nx-signature: {signature} {body}",
                body.len()
            )
        })
        .collect();
    expected.sort();
    assert_eq!(requests, expected);
}

/// What a module does when it is called in turn like by a worker.
fn behaviour(module: &[u8]) -> Vec<String> {
    let (engine, module) = compile_wasm_module(module).unwrap();
    let targets = ["http://first".to_string(), "http://second".to_string()];
    let mut plugin: WasmGenerator<HttpRequestSpec> =
        WasmGenerator::new(&engine, &module, &targets).unwrap();
    let mut requests = Vec::new();
    for request_id in 0..12u64 {
        if request_id == 8 {
            plugin.update_targets(vec!["http://third".to_string()].into());
        }
        let now = Instant::now();
        let context = RequestContext {
            request_id,
            intended_time: now,
            actual_time: now,
            sent_time: now,
            dispatch_time: now,
            core_id: (request_id % 3) as usize,
            is_sampled: false,
            session_id: None,
        };
        requests.push(format!("{:?}", plugin.generate(&context)));
        // Responses with and without the header that one of the modules uses.
        // Names of headers arrive in lower case.
        let headers = (request_id % 4 == 2)
            .then(|| vec![("x-session-token".to_string(), format!("token-{request_id}"))]);
        plugin.on_response(&ExecutionResult {
            request_id,
            intended_time: now,
            actual_time: now,
            sent_time: now,
            dispatch_time: now,
            timing: TimingBreakdown::default(),
            status: Some(200),
            bytes_sent: 1,
            bytes_received: 1,
            response_size: 1,
            error: None,
            response_headers: headers,
            response_body: None,
        });
    }
    requests
}

/// Tests and benchmarks use committed modules. They have to do what their
/// sources do.
#[test]
fn committed_modules_behave_like_their_sources() {
    for (committed, source, module) in [
        (
            "netanvil_guest_wasm",
            "crates/netanvil-plugin/guest-wasm",
            "netanvil_guest_wasm",
        ),
        (
            "netanvil_guest_wasm_response",
            "examples/wasm-plugin-response",
            "example_wasm_plugin_response",
        ),
    ] {
        let committed = shop::repository()
            .join("crates/netanvil-plugin/testdata")
            .join(format!("{committed}.wasm"));
        let fresh = build(source, module);
        assert_eq!(
            behaviour(&std::fs::read(&committed).unwrap()),
            behaviour(&std::fs::read(fresh).unwrap()),
            "{committed:?} does not do what {source} does: build it again and commit it"
        );
    }
}
