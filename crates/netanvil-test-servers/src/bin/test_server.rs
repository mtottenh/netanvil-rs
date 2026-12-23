//! Multicall test server binary.
//!
//! Supports three invocation modes:
//!
//! 1. **Subcommands**: `netanvil-test-server tcp --port 9000 --workers 4`
//! 2. **Symlinks** (busybox pattern): create symlinks named `netanvil-tcp-echo`,
//!    `netanvil-udp-echo`, `netanvil-dns-echo` → the binary detects argv[0] and
//!    behaves as the corresponding single-protocol server.
//! 3. **Multi-protocol**: `netanvil-test-server multi --tcp-port 9000 --udp-port 9001`

use netanvil_test_servers::cli::{self, Command, CommonArgs, DnsArgs, MultiArgs, TcpArgs, UdpArgs};
use netanvil_test_servers::reporter::ReportMode;
use netanvil_test_servers::{ServerConfig, TestServer};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn parse_report_mode(s: &str) -> ReportMode {
    if let Some(port_str) = s.strip_prefix("prometheus:") {
        let port: u16 = port_str.parse().unwrap_or_else(|_| {
            eprintln!("Invalid prometheus port: '{}'", port_str);
            std::process::exit(1);
        });
        ReportMode::Prometheus { port }
    } else {
        match s {
            "text" => ReportMode::Text,
            "json" => ReportMode::Json,
            _ => ReportMode::None,
        }
    }
}

fn load_fill_pattern(common: &CommonArgs) -> Option<Vec<u8>> {
    common.fill_data.as_ref().map(|path| {
        std::fs::read(path).unwrap_or_else(|e| {
            eprintln!("Failed to read fill-data file '{}': {}", path, e);
            std::process::exit(1);
        })
    })
}

fn base_config(common: &CommonArgs) -> ServerConfig {
    ServerConfig {
        fill_pattern: load_fill_pattern(common),
        report_mode: parse_report_mode(&common.report),
        report_interval_secs: common.report_interval,
        num_workers: common.workers,
        pin_cores: common.pin_cores,
        ..Default::default()
    }
}

fn print_addrs_and_park(server: &TestServer, workers: usize) {
    if let Some(addr) = server.tcp_addr() {
        eprintln!("TCP test server listening on {}", addr);
    }
    if let Some(addr) = server.udp_addr() {
        eprintln!("UDP test server listening on {}", addr);
    }
    if let Some(addr) = server.dns_addr() {
        eprintln!("DNS test server listening on {}", addr);
    }

    if server.tcp_addr().is_none() && server.udp_addr().is_none() && server.dns_addr().is_none() {
        eprintln!("No listeners configured.");
        std::process::exit(1);
    }

    eprintln!(
        "Press Ctrl+C to stop ({} worker{})",
        workers,
        if workers == 1 { "" } else { "s" }
    );
    loop {
        std::thread::park();
    }
}

// ---------------------------------------------------------------------------
// run_* functions
// ---------------------------------------------------------------------------

fn run_tcp(args: TcpArgs) {
    let config = ServerConfig {
        max_connections: args.max_connections,
        tcp_health_sample_rate: args.tcp_health_sample_rate,
        ..base_config(&args.common)
    };
    let workers = config.num_workers;
    let server = TestServer::builder().tcp(args.port).config(config).build();
    print_addrs_and_park(&server, workers);
}

fn run_udp(args: UdpArgs) {
    let config = ServerConfig {
        udp_idle_timeout_secs: args.udp_idle_timeout,
        udp_pacing_bps: args.udp_pacing_bps,
        udp_latency_us: args.udp_latency_us,
        udp_drop_rate: args.udp_drop_rate,
        ..base_config(&args.common)
    };
    let workers = config.num_workers;
    let server = TestServer::builder().udp(args.port).config(config).build();
    print_addrs_and_park(&server, workers);
}

fn run_dns(args: DnsArgs) {
    let config = base_config(&args.common);
    let workers = config.num_workers;
    let server = TestServer::builder().dns(args.port).config(config).build();
    print_addrs_and_park(&server, workers);
}

fn run_multi(args: MultiArgs) {
    let config = ServerConfig {
        max_connections: args.max_connections,
        tcp_health_sample_rate: args.tcp_health_sample_rate,
        udp_idle_timeout_secs: args.udp_idle_timeout,
        udp_pacing_bps: args.udp_pacing_bps,
        udp_latency_us: args.udp_latency_us,
        udp_drop_rate: args.udp_drop_rate,
        ..base_config(&args.common)
    };
    let workers = config.num_workers;
    let mut builder = TestServer::builder().config(config);

    if let Some(port) = args.tcp_port {
        builder = builder.tcp(port);
    }
    if let Some(port) = args.udp_port {
        builder = builder.udp(port);
    }
    if let Some(port) = args.dns_port {
        builder = builder.dns(port);
    }

    let server = builder.build();
    print_addrs_and_park(&server, workers);
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn main() {
    tracing_subscriber::fmt::init();

    match cli::parse(std::env::args_os()).unwrap_or_else(|e| e.exit()) {
        Command::Tcp(args) => run_tcp(args),
        Command::Udp(args) => run_udp(args),
        Command::Dns(args) => run_dns(args),
        Command::Multi(args) => run_multi(args),
    }
}
