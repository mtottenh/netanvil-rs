//! Core traits and types for the netanvil-rs load testing framework.
//!
//! This crate defines the contracts between all other crates.
//! It has no runtime dependency (no compio, no tokio).

pub mod config;
pub mod controller;
pub mod counts;
pub mod criteria;
pub mod distribution;
pub mod dns_spec;
pub mod error;
pub mod failure;
mod hidden;
pub mod kinds;
pub mod load;
pub mod metrics;
pub mod node;
pub mod old_format;
pub mod parse;
pub mod placement;
pub mod rank;
pub mod redis_spec;
pub mod request;
mod secret;
pub mod signal;
pub mod submission;
pub mod target;
pub mod tcp_spec;
pub mod text;
pub mod traits;
pub mod udp_spec;
mod validate;
mod validation;

pub use config::{
    BackoffConfig, BaselineMultiplier, BoundsConfig, CongestionAvoidanceConfig, ConnectionConfig,
    ConnectionPolicy, ConstraintClassConfig, ConstraintConfig, CooldownPolicyConfig, DnsMode,
    DnsProtocolConfig, EventLogOutput, ExternalMetricRef, FloorPolicyConfig, GainsConfig,
    HttpProtocolConfig, HttpVersion, InFlightCap, IncreasePolicyConfig, InternalMetric, MetricRef,
    MissingSignalBehavior, PluginConfig, PluginLimits, ProtocolConfig, RateChangeLimitsConfig,
    RateConfig, RedisProtocolConfig, RequestBody, ResponseSignalConfig, SchedulerConfig,
    SetpointConstraintConfig, SignalAggregation, SignalDirection, SmootherConfig, TargetMetric,
    TcpProtocolConfig, TestConfig, ThresholdConstraintConfig, ThresholdSource, TlsClientConfig,
    UdpMatching, UdpProtocolConfig, WarmupConfig, POLICY_TICK,
};
pub use controller::{
    BeforePause, ControllerInfo, ControllerMetric, ControllerType, ControllerView, HoldCommand,
    HoldState,
};
pub use counts::{
    header_value_bytes, merge_header_counts, Counts, FastOpenCounts, HeaderCounts, HeaderValues,
    SignalValues, MAX_HEADER_VALUE_BYTES, MAX_SIGNAL_VALUE,
};
pub use criteria::{Criterion, Judgement, Measured, Verdict};
pub use distribution::{CountDistribution, ValueDistribution, WeightedValue};
pub use dns_spec::{DnsQueryType, DnsRequestSpec};
pub use error::{NetAnvilError, Result, MORE_FILES};
pub use failure::{FailureKind, FirstError, FirstErrors, REQUEST_FAILED};
pub use hidden::{WithoutContent, HIDDEN};
pub use kinds::{PluginType, Protocol};
pub use load::PlannedLoad;
pub use metrics::{
    ClientSignal, ConnectionUse, ConnectionWaits, LatencyPercentiles, LossRange, MetricsSnapshot,
    MetricsSummary, PacketCounterDeltas, RateDecision, SaturationAssessment, SaturationInfo,
    ServerSignal, TcpHealthSnapshot, WorkerDrops, MAX_WORST_WORKERS,
};
pub use node::{NodeId, NodeInfo, NodeState};
pub use parse::ParseError;
pub use placement::Placement;
pub use rank::Waited;
pub use redis_spec::RedisRequestSpec;
pub use request::{
    ClientError, Delays, ExecutionError, ExecutionResult, FastOpen, HttpRequestSpec,
    LatencyEvidence, Outcome, ProtocolSpec, RequestContext, TimingBreakdown,
};
pub use secret::Secret;
pub use signal::{
    read_answer, MetricsSource, SignalName, SignalStore, TooManySignals, MAX_SIGNALS,
    MAX_SIGNAL_BYTES, SIGNAL_LIFETIME,
};
pub use submission::{Artifacts, SubmissionPolicy};
pub use tcp_spec::{TcpFraming, TcpRequestSpec, TcpTestMode};
pub use traits::{
    EventRecorder, GenerateError, HttpGenerator, HttpTransformer, MetricsCollector, NextRequest,
    NoopEventRecorder, NoopPacketSource, PacketCounterSource, RateController, RequestExecutor,
    RequestGenerator, RequestScheduler, RequestTransformer,
};
pub use udp_spec::UdpRequestSpec;
pub use validation::{
    check_headers, check_not_too_long, check_rps, CONTROL_INTERVALS, MAX_CONSTRAINTS, MAX_CRITERIA,
    MAX_DURATION, MAX_HEADERS, MAX_RPS, MIN_RPS,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    #[test]
    fn request_context_construction() {
        let now = Instant::now();
        let ctx = RequestContext {
            request_id: 42,
            intended_time: now,
            actual_time: now,
            sent_time: now,
            dispatch_time: now,
            core_id: 0,
            is_sampled: false,
            session_id: None,
        };
        assert_eq!(ctx.request_id, 42);
        assert_eq!(ctx.core_id, 0);
        assert!(!ctx.is_sampled);
    }

    #[test]
    fn request_spec_clone() {
        let spec = HttpRequestSpec {
            method: http::Method::POST,
            url: "http://example.com".to_string(),
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: Some(b"{}"[..].into()),
            ..Default::default()
        };
        let clone = spec.clone();
        assert_eq!(clone.url, "http://example.com");
        assert_eq!(clone.headers.len(), 1);
    }

    #[test]
    fn test_config_serde_roundtrip() {
        let config = TestConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        let parsed: TestConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.targets, config.targets);
        assert_eq!(parsed.cores, config.cores);
    }

    #[test]
    fn test_config_initial_rps() {
        let config = TestConfig {
            rate: RateConfig::Static { rps: 500.0 },
            ..Default::default()
        };
        assert_eq!(config.initial_rps(), 500.0);

        let config = TestConfig {
            rate: RateConfig::Step {
                steps: vec![
                    (Duration::from_secs(0), 100.0),
                    (Duration::from_secs(5), 200.0),
                ],
            },
            ..Default::default()
        };
        assert_eq!(config.initial_rps(), 100.0);
    }

    #[test]
    fn metrics_summary_default() {
        let s = MetricsSummary::default();
        assert_eq!(s.total_requests, 0);
        assert_eq!(s.error_rate, None);
    }

    // Compile test: RequestScheduler requires Send (for timer thread architecture).
    // Box<dyn RequestScheduler> must be Send.
    fn _assert_box_scheduler_is_send(s: Box<dyn RequestScheduler>) {
        fn assert_send<T: Send>(_: &T) {}
        assert_send(&s);
    }

    // Compile test: other hot-path traits remain !Send (Rc-based sharing on I/O workers).
    fn _assert_rc_generator_compiles(g: Rc<HttpGenerator>) {
        let _ = g;
    }

    #[test]
    fn node_info_serde_roundtrip() {
        let info = NodeInfo {
            id: NodeId("agent-1".into()),
            addr: "10.0.0.1:9090".into(),
            cores: 8,
            state: NodeState::Running,
        };
        let json = serde_json::to_string(&info).unwrap();
        let parsed: NodeInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.id, info.id);
        assert_eq!(parsed.cores, 8);
        assert_eq!(parsed.state, NodeState::Running);
    }

    #[test]
    fn target_metric_external_serde_roundtrip() {
        let metric = TargetMetric::External {
            name: "load".into(),
        };
        let json = serde_json::to_string(&metric).unwrap();
        let parsed: TargetMetric = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, TargetMetric::External { name } if name == "load"));
    }
}
