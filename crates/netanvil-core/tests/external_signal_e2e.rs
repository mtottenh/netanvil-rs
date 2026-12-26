//! What the engine does with a source of signals and at a high rate, where
//! it takes real sockets, other threads or CPU time to show it.
//!
//! How a signal moves the rate is in `engine_with_target.rs`, on a simulated
//! clock and with a target that reports its load. Here, one test shows that a
//! signal which is asked for over HTTP gets as far as that.

mod common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{http_test, run_test};
use netanvil_http::HttpExecutor;
use netanvil_types::{
    BoundsConfig, ConstraintConfig, ExternalMetricRef, GainsConfig, MetricRef, MetricsSource,
    MissingSignalBehavior, RateConfig, SetpointConstraintConfig, SignalDirection, TestConfig,
};

/// A server that answers `GET /` and counts the requests. `GET /stats` says
/// that its load is 100.
fn start_server() -> (SocketAddr, Arc<AtomicU64>) {
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let request_count = Arc::new(AtomicU64::new(0));
    let count = request_count.clone();

    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            use axum::routing::get;

            let app = axum::Router::new()
                .route(
                    "/",
                    get(move || {
                        count.fetch_add(1, Ordering::Relaxed);
                        async { "OK" }
                    }),
                )
                .route("/stats", get(|| async { r#"{"load": 100.0}"# }));

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            addr_tx.send(addr).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });

    let addr = addr_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    (addr, request_count)
}

/// The poller is a thread of its own, which a simulated clock does not reach.
/// What it reads has to arrive in the windows of the coordinator, and at the
/// controller: a load of 100 where 70 is wanted takes the rate down.
#[test]
fn a_signal_that_is_asked_for_over_http_reaches_the_controller() {
    let (server_addr, _) = start_server();
    let load = MetricRef::External(ExternalMetricRef {
        name: "load".into(),
        direction: SignalDirection::default(),
        stale_after_ticks: 3,
        on_missing: MissingSignalBehavior::default(),
    });
    let config = TestConfig {
        targets: vec![format!("http://{server_addr}/")],
        duration: Duration::from_secs(4),
        rate: RateConfig::Adaptive {
            bounds: BoundsConfig {
                min_rps: 50.0,
                max_rps: 5000.0,
            },
            warmup: None,
            initial_rps: Some(500.0),
            constraints: vec![ConstraintConfig::Setpoint(SetpointConstraintConfig {
                id: "load".into(),
                metric: load,
                smoother: None,
                target: 70.0,
                gains: GainsConfig::Manual {
                    kp: 0.3,
                    ki_per_s: 0.1,
                    kd_s: 0.1,
                },
            })],
            increase: None,
            cooldown: None,
            floor: None,
            rate_change_limits: None,
        },
        cores: 1,
        control_interval: Duration::from_secs(1),
        external_metrics: Some(MetricsSource {
            url: format!("http://{server_addr}/stats"),
            field: "load".into(),
        }),
        ..Default::default()
    };
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let ticks = seen.clone();
    http_test(config, |_| {
        HttpExecutor::with_timeout(Duration::from_secs(5))
    })
    .on_progress(move |update| {
        let signals = update.window.external_signals.clone();
        ticks.borrow_mut().push((signals, update.target_rps));
    })
    .run()
    .unwrap();

    let seen = seen.borrow();
    let with_signal = seen.iter().filter(|(signals, _)| !signals.is_empty());
    let signals: Vec<_> = with_signal.map(|(signals, _)| signals.clone()).collect();
    assert!(!signals.is_empty(), "no window has the signal: {seen:?}");
    for signal in &signals {
        assert_eq!(*signal, [("load".to_string(), 100.0)]);
    }
    let (_, last_rate) = seen.last().unwrap();
    assert!(*last_rate < 500.0, "the rate did not go down: {seen:?}");
}

/// The loop that asks for signals is also the one that stops the test.
#[test]
fn an_endless_answer_does_not_hold_up_the_control_loop() {
    use std::io::{Read, Write};
    let (server_addr, _) = start_server();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let metrics_addr = listener.local_addr().unwrap();
    let (asked_tx, asked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = asked_tx.send(());
            std::thread::spawn(move || {
                let _ = stream.read(&mut [0; 4096]);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
                while stream.write_all(b" ").is_ok() {
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
        }
    });
    let config = |url: String| TestConfig {
        targets: vec![format!("http://{server_addr}/")],
        duration: Duration::from_secs(6),
        rate: RateConfig::Static { rps: 20.0 },
        cores: 1,
        control_interval: Duration::from_secs(1),
        external_metrics: Some(MetricsSource {
            url,
            field: "load".into(),
        }),
        ..Default::default()
    };
    let ticks = std::rc::Rc::new(std::cell::Cell::new(0));
    let run = |url: String| {
        let ticks = ticks.clone();
        http_test(config(url), |_| {
            HttpExecutor::with_timeout(Duration::from_secs(5))
        })
        .on_progress(move |_| ticks.set(ticks.get() + 1))
        .run()
    };
    run(format!("http://{metrics_addr}/")).unwrap();
    asked.try_recv().expect("the endpoint was asked");
    // There is time for six, or for three if each waits for an answer.
    assert!(ticks.get() >= 4, "{} ticks", ticks.get());

    let error = run(format!("https://{metrics_addr}/")).unwrap_err();
    assert!(error.to_string().contains("only http://"), "{error}");
}

#[test]
fn high_rps_does_not_stall_worker() {
    // Regression test: previously, >500 RPS per core caused the scheduling
    // loop to busy-spin in precision_sleep_until, starving I/O tasks.
    let (server_addr, request_count) = start_server();

    let config = TestConfig {
        targets: vec![format!("http://{}/", server_addr)],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 2000.0 },
        cores: 1,
        timeout: Some(Duration::from_secs(5)),
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| {
        HttpExecutor::with_timeout(Duration::from_secs(5))
    })
    .unwrap();

    // At 2000 RPS for 3 seconds, we expect ~6000 requests.
    // Allow wide tolerance since this is a real HTTP server.
    assert!(
        result.total_requests > 2000,
        "at 2000 RPS for 3s, expected >2000 requests, got {} (rate: {:.0} req/s)",
        result.total_requests,
        result.request_rate,
    );

    let server_count = request_count.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        server_count > 2000,
        "server should have received >2000 requests, got {server_count}"
    );
}
