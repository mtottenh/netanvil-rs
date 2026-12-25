use std::time::Duration;

use netanvil_core::GenericTestBuilder;
use netanvil_dns::{
    DnsExecutor, DnsNoopTransformer, DnsQueryType, DnsRequestSpec, SimpleDnsGenerator,
};
use netanvil_types::{
    HttpProtocolConfig, ProtocolConfig, RateConfig, RequestGenerator, RequestTransformer,
    TestConfig,
};

#[test]
fn test_dns_query_a_record() {
    let server = netanvil_test_servers::dns::start_dns_echo();
    let servers = vec![server.addr];
    let domains = vec!["example.com".to_string()];

    let config = TestConfig {
        targets: vec![format!("{}", server.addr)],
        duration: Duration::from_secs(2),
        rate: RateConfig::Static { rps: 50.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| DnsExecutor::with_timeout(Duration::from_secs(5)),
        Box::new(move |_| {
            Box::new(SimpleDnsGenerator::new(
                servers.clone(),
                domains.clone(),
                DnsQueryType::A,
                true,
            )) as Box<dyn RequestGenerator<Spec = DnsRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(DnsNoopTransformer) as Box<dyn RequestTransformer<Spec = DnsRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert!(result.total_requests > 0, "expected some requests, got 0");
    assert_eq!(
        result.total_errors, 0,
        "expected 0 errors, got {:?}",
        result.counts
    );
}

#[test]
fn test_dns_multiple_domains() {
    let server = netanvil_test_servers::dns::start_dns_echo();
    let servers = vec![server.addr];
    let domains = vec![
        "example.com".to_string(),
        "google.com".to_string(),
        "github.com".to_string(),
    ];

    let config = TestConfig {
        targets: vec![format!("{}", server.addr)],
        duration: Duration::from_secs(2),
        rate: RateConfig::Static { rps: 100.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| DnsExecutor::with_timeout(Duration::from_secs(5)),
        Box::new(move |_| {
            Box::new(SimpleDnsGenerator::new(
                servers.clone(),
                domains.clone(),
                DnsQueryType::A,
                true,
            )) as Box<dyn RequestGenerator<Spec = DnsRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(DnsNoopTransformer) as Box<dyn RequestTransformer<Spec = DnsRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert!(result.total_requests > 0);
    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
}

#[test]
fn test_dns_no_server_timeout() {
    // A port that was free a moment ago has no server.
    let addr = std::net::UdpSocket::bind("127.0.0.1:0")
        .and_then(|socket| socket.local_addr())
        .unwrap();
    let config = TestConfig {
        targets: vec![addr.to_string()],
        duration: Duration::from_secs(2),
        rate: RateConfig::Static { rps: 10.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| DnsExecutor::with_timeout(Duration::from_millis(200)),
        Box::new(move |_| {
            Box::new(SimpleDnsGenerator::new(
                vec![addr],
                vec!["example.com".to_string()],
                DnsQueryType::A,
                true,
            )) as Box<dyn RequestGenerator<Spec = DnsRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(DnsNoopTransformer) as Box<dyn RequestTransformer<Spec = DnsRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert!(result.total_requests > 0);
    assert_eq!(
        result.total_errors, result.total_requests,
        "{:?}",
        result.counts
    );
}

#[test]
fn test_dns_lua_plugin() {
    let server = netanvil_test_servers::dns::start_dns_echo();

    let script = r#"
        function generate(ctx)
            return {
                query_name = "user" .. ctx.request_id .. ".example.com",
                query_type = "A",
                recursion = true
            }
        end
    "#;

    let script_owned = script.to_string();
    let server_addr = server.addr;

    let config = TestConfig {
        targets: vec![format!("{}", server.addr)],
        duration: Duration::from_secs(2),
        rate: RateConfig::Static { rps: 50.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| DnsExecutor::with_timeout(Duration::from_secs(5)),
        Box::new(move |_| {
            use netanvil_plugin_luajit::LuaJitGenerator;

            let targets = vec![format!("{}", server_addr)];

            Box::new(
                LuaJitGenerator::<DnsRequestSpec>::new(&script_owned, &targets)
                    .expect("LuaJIT init failed"),
            ) as Box<dyn RequestGenerator<Spec = DnsRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(DnsNoopTransformer) as Box<dyn RequestTransformer<Spec = DnsRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert!(
        result.total_requests > 0,
        "expected some requests from Lua plugin, got 0"
    );
    assert_eq!(
        result.total_errors, 0,
        "expected 0 errors with Lua DNS plugin, got {:?}",
        result.counts
    );
}
