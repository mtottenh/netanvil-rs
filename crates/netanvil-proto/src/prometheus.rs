//! A running test in the text format of Prometheus.
//!
//! This is the only place that writes it, so a test, an agent and a leader export the
//! same names. They have the base units that Prometheus asks for, unlike the JSON. When its
//! own certificates end is added by the service that shows them.

use std::fmt::{Display, Write};

use netanvil_types::{FailureKind, FastOpenCounts, SaturationAssessment};

use crate::live::{LiveAgent, LiveView, Window};
use crate::result::{Packets, SaturationSection, Totals};

/// The type of the answer over HTTP.
pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// `node_id` becomes a label. `view` is that of the current or the last test, if there is
/// one. Without it, all that is known is that no test runs.
pub fn write(view: Option<&LiveView>, node_id: Option<&str>) -> String {
    let labels = match node_id {
        Some(id) => vec![("node_id", id)],
        None => Vec::new(),
    };
    let mut out = Writer {
        text: String::with_capacity(8 * 1024),
        labels,
    };
    let window = view.and_then(|view| view.window.as_ref());
    out.gauge(
        "test_running",
        "Whether a test runs, from its first measurement to its end (0 or 1).",
        Some(u8::from(window.is_some())),
    );
    if let Some(view) = view {
        out.totals(view);
        out.window(view, window);
        out.agents(view.agents.as_deref());
        for metric in &view.controller_state {
            let kind = match metric.is_counter() {
                true => "counter",
                false => "gauge",
            };
            let sample = [(&[][..], Some(metric.value))];
            out.family(metric.name, kind, metric.help, sample);
        }
    }
    out.text
}

/// What a leader knows about an agent without a test, too.
pub struct KnownAgent<'a> {
    /// What the agent calls itself.
    pub id: &'a str,
    /// When its certificate ends, in seconds since 1970.
    pub certificate_until: Option<u64>,
    /// How often somebody else has used it in the name of the leader.
    pub unknown_uses: u64,
}

/// To be added to what a leader [writes](write()) about a test.
pub fn write_agents(agents: &[KnownAgent]) -> String {
    let mut out = Writer {
        text: String::new(),
        labels: Vec::new(),
    };
    let each = |value: fn(&KnownAgent) -> Option<u64>| -> Vec<_> {
        let samples = agents
            .iter()
            .map(|agent| ([("node_id", agent.id)], value(agent)));
        samples.collect()
    };
    out.family(
        "netanvil_node_certificate_end_timestamp_seconds",
        "gauge",
        "When the certificate of the agent ends.",
        flat(&each(|agent| agent.certificate_until)),
    );
    out.family(
        "netanvil_node_unknown_uses_total",
        "counter",
        "How often somebody else has used the agent in the name of this leader.",
        flat(&each(|agent| Some(agent.unknown_uses))),
    );
    out.text
}

struct Writer<'a> {
    text: String,
    /// Of every sample.
    labels: Vec<(&'a str, &'a str)>,
}

type Labels<'l> = &'l [(&'l str, &'l str)];

impl Writer<'_> {
    fn totals(&mut self, view: &LiveView) {
        // Without `..`, so that a new number is exported, or is said not to be.
        let &Totals {
            total_requests,
            total_errors,
            error_ratio,
            generator_errors,
            in_flight_drops,
            backpressure_drops,
            abandoned_requests,
            unanswered,
            bytes_sent,
            bytes_received,
            packets,
            tcp_fast_open,
            md5_mismatches,
            event_log_drops,

            // Below, by the name of their kind.
            rejected: _,
            not_connected: _,
            timeouts: _,
            broken: _,
            client_errors: _,
            // They are text.
            first_errors: _,
        } = &view.totals;
        self.counter(
            "requests_total",
            "Requests with an outcome.",
            Some(total_requests),
        );
        self.counter(
            "errors_total",
            "Requests that did not succeed.",
            Some(total_errors),
        );
        let failures = FailureKind::of_errors().map(|kind| ([("outcome", kind.name())], kind));
        let failures: Vec<_> = failures.collect();
        let failures = failures
            .iter()
            .map(|(label, kind)| (&label[..], view.totals.failed(*kind)));
        self.family(
            "netanvil_failures_total",
            "counter",
            "Errors by what became of the request.",
            failures,
        );
        for (name, help, count) in [
            (
                "generator_errors_total",
                "Requests never sent because they could not be generated.",
                generator_errors,
            ),
            (
                "in_flight_drops_total",
                "Requests not sent because too many others were outstanding.",
                in_flight_drops,
            ),
            (
                "backpressure_drops_total",
                "Requests not sent because a worker was behind.",
                backpressure_drops,
            ),
            (
                "abandoned_requests_total",
                "Requests without an outcome at the end of the test.",
                abandoned_requests,
            ),
            (
                "unanswered_requests_total",
                "Requests that waited in vain. The latencies do not include them.",
                unanswered,
            ),
            ("sent_bytes_total", "Bytes sent to the targets.", bytes_sent),
            (
                "received_bytes_total",
                "Bytes received from the targets.",
                bytes_received,
            ),
            (
                "md5_mismatches_total",
                "Responses whose body did not have the MD5 that they claimed.",
                md5_mismatches,
            ),
            (
                "event_log_drops_total",
                "Requests that are missing in the event log.",
                event_log_drops,
            ),
        ] {
            self.counter(name, help, count);
        }
        if let Some(packets) = packets {
            let Packets {
                sent,
                received,
                lost,
                given_up,
                surplus,
                // Follows from the others.
                loss_ratio: _,
            } = packets;
            for (name, help, count) in [
                ("packets_sent_total", "Datagrams sent.", sent),
                (
                    "packets_received_total",
                    "Datagrams that were answered.",
                    received,
                ),
                (
                    "packets_lost_total",
                    "Datagrams that were not answered in time.",
                    lost,
                ),
                (
                    "packets_given_up_total",
                    "Datagrams that the client stopped waiting for before they counted as lost.",
                    given_up,
                ),
                (
                    "packets_surplus_total",
                    "Replies more than there were requests, a sign that others may hide lost ones.",
                    surplus,
                ),
            ] {
                self.counter(name, help, Some(count));
            }
        }
        if let Some(fast_open) = tcp_fast_open {
            let FastOpenCounts {
                accepted,
                no_cookie,
                ignored,
                lost,
            } = fast_open;
            let outcomes = [
                ("accepted", accepted),
                ("no_cookie", no_cookie),
                ("ignored", ignored),
                ("lost", lost),
            ];
            let outcomes = outcomes.map(|(outcome, count)| ([("outcome", outcome)], count));
            let samples = outcomes.iter();
            self.family(
                "netanvil_tcp_fast_open_connections_total",
                "counter",
                "Connections opened with TCP Fast Open, by what became of the data.",
                samples.map(|(label, count)| (&label[..], Some(count))),
            );
        }
        self.gauge(
            "error_ratio",
            "Part of the requests that failed since the start (0-1).",
            error_ratio,
        );
        self.gauge(
            "elapsed_seconds",
            "Time since the start of the test.",
            Some(view.elapsed_secs),
        );
        self.histogram(view);
    }

    fn histogram(&mut self, view: &LiveView) {
        let name = "netanvil_latency_seconds";
        self.head(name, "histogram", "Latency of successful requests.");
        let bucket = format!("{name}_bucket");
        for (bound, count) in view.latencies.cumulative() {
            self.sample(&bucket, &[("le", &bound.to_string())], count);
        }
        let count = view.latencies.count();
        self.sample(&bucket, &[("le", "+Inf")], count);
        self.sample(&format!("{name}_sum"), &[], view.latencies.sum_secs());
        self.sample(&format!("{name}_count"), &[], count);
    }

    /// What belongs to a window is missing without one, apart from the rates.
    fn window(&mut self, view: &LiveView, window: Option<&Window>) {
        self.gauge(
            "requests_per_second",
            "Requests completed per second in the latest window.",
            Some(window.map_or(0.0, |w| w.request_rate_rps)),
        );
        self.gauge(
            "target_requests_per_second",
            "Requests per second that the test aims for.",
            Some(view.target_rps),
        );
        let Some(window) = window else { return };
        let &Window {
            latency_p50_ms,
            latency_p90_ms,
            latency_p99_ms,
            service_time_p50_ms,
            service_time_p90_ms,
            service_time_p99_ms,
            in_flight,
            ref saturation,

            // Above.
            request_rate_rps: _,
            // Prometheus works them out for any time, from the counters.
            error_ratio: _,
            throughput_send_mbps: _,
            throughput_recv_mbps: _,
            // Not exported.
            in_flight_limit: _,
        } = window;
        let secs = |ms: Option<f64>| ms.map(|ms| ms / 1e3);
        for (name, help, [p50, p90, p99]) in [
            (
                "netanvil_window_latency_seconds",
                "Latency of the successful requests of the latest window.",
                [latency_p50_ms, latency_p90_ms, latency_p99_ms],
            ),
            (
                "netanvil_window_service_time_seconds",
                "The same without the delay inside the client.",
                [
                    service_time_p50_ms,
                    service_time_p90_ms,
                    service_time_p99_ms,
                ],
            ),
        ] {
            let samples = [
                (&[("quantile", "0.5")][..], secs(p50)),
                (&[("quantile", "0.9")][..], secs(p90)),
                (&[("quantile", "0.99")][..], secs(p99)),
            ];
            self.family(name, "gauge", help, samples);
        }
        self.gauge(
            "in_flight_requests",
            "Requests that are outstanding.",
            Some(in_flight),
        );

        let &SaturationSection {
            assessment,
            workers_behind,
            timer_delay_mean_ms,
            timer_delay_max_ms,
            worker_delay_mean_ms,
            worker_delay_max_ms,
            task_delay_mean_ms,
            task_delay_max_ms,
            scheduling_delay_mean_ms,
            scheduling_delay_max_ms,
            connection_wait_mean_ms,
            connection_wait_max_ms,
            connection_wait_ratio,
            service_time_usual_ms,
            service_time_mean_ms,
            handout_lead_mean_ms,
            spin_ratio,
            rate_achievement_ratio,
            cpu_affinity_ratio,
            tcp_rtt_mean_ms,
            tcp_rtt_max_ms,
            tcp_retransmit_ratio,

            // The reasons for the assessment. Those that matter have numbers here.
            client_signals: _,
            server_signals: _,
            only_some_workers_behind: _,
            worst_workers: _,
            // Not exported. The drops are, in `totals`.
            backpressure_ratio: _,
            delayed_request_ratio: _,
        } = saturation;
        let is = |what: fn(SaturationAssessment) -> bool| assessment.map(what).map(u8::from);
        self.gauge(
            "client_saturated",
            "Whether the client is the bottleneck (0 or 1).",
            is(SaturationAssessment::is_client_saturated),
        );
        self.gauge(
            "server_saturated",
            "Whether the target is the bottleneck (0 or 1).",
            is(SaturationAssessment::is_server_saturated),
        );
        self.gauge(
            "too_few_connections",
            "Whether requests waited for connections, or gave up, because of too few connections or a slow target (0 or 1).",
            assessment.map(|_| u8::from(saturation.has_too_few_connections())),
        );
        self.gauge(
            "workers_behind",
            "Workers that dropped much more of their requests than the others.",
            workers_behind,
        );
        for (name, help, value) in [
            (
                "timer_delay_mean_seconds",
                "Mean time that requests were handed out after they were due.",
                secs(timer_delay_mean_ms),
            ),
            (
                "timer_delay_max_seconds",
                "Longest time that a request was handed out after it was due.",
                secs(timer_delay_max_ms),
            ),
            (
                "worker_delay_mean_seconds",
                "Mean time that requests, due and handed out, waited for their worker.",
                secs(worker_delay_mean_ms),
            ),
            (
                "worker_delay_max_seconds",
                "Longest time that a request, due and handed out, waited for its worker.",
                secs(worker_delay_max_ms),
            ),
            (
                "task_delay_mean_seconds",
                "Mean time from when the worker took a request until its task ran.",
                secs(task_delay_mean_ms),
            ),
            (
                "task_delay_max_seconds",
                "Longest time from when the worker took a request until its task ran.",
                secs(task_delay_max_ms),
            ),
            (
                "scheduling_delay_mean_seconds",
                "Mean time that requests started after they were due.",
                secs(scheduling_delay_mean_ms),
            ),
            (
                "scheduling_delay_max_seconds",
                "Longest time that a request started after it was due.",
                secs(scheduling_delay_max_ms),
            ),
            (
                "connection_wait_mean_seconds",
                "Mean time that requests waited for a connection.",
                secs(connection_wait_mean_ms),
            ),
            (
                "connection_wait_max_seconds",
                "Longest time that a request waited for a connection.",
                secs(connection_wait_max_ms),
            ),
            (
                "connection_wait_ratio",
                "Part of the requests that waited longer for a connection than the target then took (0-1).",
                connection_wait_ratio,
            ),
            (
                "service_time_usual_seconds",
                "Lowest median service time of any 100 successive requests since the start.",
                secs(service_time_usual_ms),
            ),
            (
                "service_time_mean_seconds",
                "Mean service time. If it is much higher than the usual one, look for pauses of the target.",
                secs(service_time_mean_ms),
            ),
            (
                "handout_lead_mean_seconds",
                "Mean time that requests were handed out before they were due: a reserve, not a delay.",
                secs(handout_lead_mean_ms),
            ),
            (
                "spin_ratio",
                "Part of the workers' time spent polling for a due time (0-1): spare time, not load.",
                spin_ratio,
            ),
            (
                "rate_achievement_ratio",
                "Completed requests relative to those that were due (1 = all, even if late).",
                rate_achievement_ratio,
            ),
            (
                "cpu_affinity_ratio",
                "Part of the sampled reads that arrived on the CPU of their worker (0-1).",
                cpu_affinity_ratio,
            ),
            (
                "tcp_rtt_mean_seconds",
                "Mean sampled round-trip time of TCP.",
                secs(tcp_rtt_mean_ms),
            ),
            (
                "tcp_rtt_max_seconds",
                "Longest sampled round-trip time of TCP.",
                secs(tcp_rtt_max_ms),
            ),
            (
                "tcp_retransmit_ratio",
                "Retransmissions relative to all segments, on sampled connections (0-1).",
                tcp_retransmit_ratio,
            ),
        ] {
            self.gauge(name, help, value);
        }
    }

    fn agents(&mut self, agents: Option<&[LiveAgent]>) {
        let Some(agents) = agents else { return };
        self.gauge(
            "active_nodes",
            "Agents that generate load.",
            Some(agents.iter().filter(|agent| agent.active).count()),
        );
        // These are about others than the node itself.
        let labels = std::mem::take(&mut self.labels);
        fn each<V>(
            agents: &[LiveAgent],
            value: impl Fn(&LiveAgent) -> Option<V>,
        ) -> Vec<Labelled<'_, V, 1>> {
            let sample = |agent| ([("node_id", LiveAgent::id(agent))], value(agent));
            agents.iter().map(sample).collect()
        }
        self.family(
            "netanvil_node_requests_total",
            "counter",
            "Requests with an outcome, by agent.",
            flat(&each(agents, |agent| Some(agent.total_requests))),
        );
        self.family(
            "netanvil_node_active",
            "gauge",
            "Whether the agent generates load (0 or 1).",
            flat(&each(agents, |agent| Some(u8::from(agent.active)))),
        );
        let rate = |agent: &LiveAgent| {
            let window = agent.window.as_ref();
            Some(window.map_or(0.0, |window| window.request_rate_rps))
        };
        self.family(
            "netanvil_node_requests_per_second",
            "gauge",
            "Requests completed per second in the latest window, by agent.",
            flat(&each(agents, rate)),
        );
        let p99 = agents.iter().map(|agent| {
            let ms = agent.window.as_ref().and_then(|w| w.latency_p99_ms);
            let labels = [("node_id", agent.id()), ("quantile", "0.99")];
            (labels, ms.map(|ms| ms / 1e3))
        });
        let p99: Vec<_> = p99.collect();
        self.family(
            "netanvil_node_window_latency_seconds",
            "gauge",
            "Latency of the successful requests of the latest window, by agent.",
            p99.iter().map(|(labels, value)| (&labels[..], *value)),
        );
        self.labels = labels;
    }

    fn counter(&mut self, name: &str, help: &str, value: Option<u64>) {
        let name = format!("netanvil_{name}");
        self.family(&name, "counter", help, [(&[][..], value)]);
    }

    fn gauge(&mut self, name: &str, help: &str, value: Option<impl Display>) {
        let name = format!("netanvil_{name}");
        self.family(&name, "gauge", help, [(&[][..], value)]);
    }

    /// Write the samples that have a value, if there are any.
    fn family<'l>(
        &mut self,
        name: &str,
        kind: &str,
        help: &str,
        samples: impl IntoIterator<Item = (Labels<'l>, Option<impl Display>)>,
    ) {
        let mut has_head = false;
        for (labels, value) in samples {
            let Some(value) = value else { continue };
            if !std::mem::replace(&mut has_head, true) {
                self.head(name, kind, help);
            }
            self.sample(name, labels, value);
        }
    }

    fn head(&mut self, name: &str, kind: &str, help: &str) {
        self.line(format_args!("# HELP {name} {help}"));
        self.line(format_args!("# TYPE {name} {kind}"));
    }

    fn sample(&mut self, name: &str, labels: Labels, value: impl Display) {
        self.text += name;
        let all = self.labels.iter().chain(labels);
        for (i, (label, value)) in all.enumerate() {
            let start = if i == 0 { '{' } else { ',' };
            let _ = write!(self.text, "{start}{label}=\"{}\"", escaped(value));
        }
        if self.labels.len() + labels.len() > 0 {
            self.text += "}";
        }
        self.line(format_args!(" {value}"));
    }

    fn line(&mut self, line: std::fmt::Arguments) {
        // Writing to a string does not fail.
        let _ = writeln!(self.text, "{line}");
    }
}

impl LiveAgent {
    fn id(&self) -> &str {
        &self.id
    }
}

/// A value with its own labels.
type Labelled<'l, V, const N: usize> = ([(&'l str, &'l str); N], Option<V>);

fn flat<'l, V: Copy, const N: usize>(
    samples: &'l [Labelled<'l, V, N>],
) -> impl Iterator<Item = (Labels<'l>, Option<V>)> {
    samples.iter().map(|(labels, value)| (&labels[..], *value))
}

/// Agents choose their own names.
fn escaped(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    escaped.replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::AgentWindow;
    use crate::result::{SaturationSection, Totals};
    use netanvil_metrics::histogram::new_latency_histogram;
    use netanvil_metrics::LatencyBuckets;
    use netanvil_types::{
        ClientSignal, ControllerMetric, Counts, FastOpenCounts, FirstErrors, PacketCounterDeltas,
    };

    fn view() -> LiveView {
        let counts = Counts {
            requests: 100,
            errors: 10,
            rejected: 4,
            timeouts: 3,
            unanswered: 3,
            in_flight_drops: 5,
            bytes_sent: 1000,
            bytes_received: 2000,
            fast_open: FastOpenCounts {
                accepted: 6,
                lost: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let packets = PacketCounterDeltas {
            sent: 90,
            lost: 2,
            ..Default::default()
        };
        let mut latencies = new_latency_histogram();
        latencies.record_n(200_000, 60).unwrap();
        latencies.record_n(2_000_000_000, 30).unwrap();
        let metric = |name, value| ControllerMetric {
            name,
            help: "What it is.",
            value,
        };
        LiveView {
            elapsed_secs: 5.5,
            remaining_secs: 4.5,
            target_rps: 1000.0,
            totals: Totals::new(&counts, &FirstErrors::default(), &packets, 7, None),
            window: Some(Window {
                request_rate_rps: 950.5,
                latency_p50_ms: Some(5.0),
                latency_p99_ms: Some(47.0),
                service_time_p99_ms: Some(40.0),
                in_flight: 12,
                saturation: SaturationSection {
                    assessment: Some(SaturationAssessment::BothSaturated),
                    workers_behind: Some(2),
                    timer_delay_mean_ms: Some(0.5),
                    connection_wait_mean_ms: Some(1.5),
                    connection_wait_max_ms: Some(20.0),
                    connection_wait_ratio: Some(0.125),
                    service_time_usual_ms: Some(4.0),
                    service_time_mean_ms: Some(8.0),
                    spin_ratio: Some(0.25),
                    ..Default::default()
                },
                ..Default::default()
            }),
            agents: None,
            latencies: LatencyBuckets::of(&latencies),
            controller_state: vec![
                metric("netanvil_arbiter_floor_requests_per_second", 7.0),
                metric("netanvil_arbiter_backoffs_total", 3.0),
            ],
        }
    }

    fn agents() -> Vec<LiveAgent> {
        let window = Some(AgentWindow {
            request_rate_rps: 450.0,
            latency_p99_ms: Some(45.0),
        });
        let agent = |id: &str, window: Option<AgentWindow>| LiveAgent {
            id: id.into(),
            active: window.is_some(),
            total_requests: 50,
            window,
            ..Default::default()
        };
        vec![agent("a", window), agent("b", None)]
    }

    #[track_caller]
    fn has(text: &str, lines: &[&str]) {
        for line in lines {
            assert!(text.lines().any(|l| l == *line), "{line} is not in {text}");
        }
    }

    #[test]
    fn values_have_base_units_and_the_label_of_the_node() {
        let text = write(Some(&view()), Some("n1"));
        has(
            &text,
            &[
                "netanvil_test_running{node_id=\"n1\"} 1",
                "netanvil_requests_total{node_id=\"n1\"} 100",
                "netanvil_failures_total{node_id=\"n1\",outcome=\"rejected\"} 4",
                "netanvil_failures_total{node_id=\"n1\",outcome=\"timed_out\"} 3",
                "netanvil_failures_total{node_id=\"n1\",outcome=\"broken\"} 3",
                "netanvil_in_flight_drops_total{node_id=\"n1\"} 5",
                "netanvil_backpressure_drops_total{node_id=\"n1\"} 7",
                "netanvil_unanswered_requests_total{node_id=\"n1\"} 8",
                "netanvil_received_bytes_total{node_id=\"n1\"} 2000",
                "netanvil_packets_lost_total{node_id=\"n1\"} 2",
                "netanvil_tcp_fast_open_connections_total{node_id=\"n1\",outcome=\"lost\"} 1",
                "netanvil_error_ratio{node_id=\"n1\"} 0.1",
                "netanvil_latency_seconds_bucket{node_id=\"n1\",le=\"0.0001\"} 0",
                "netanvil_latency_seconds_bucket{node_id=\"n1\",le=\"0.00025\"} 60",
                "netanvil_latency_seconds_bucket{node_id=\"n1\",le=\"30\"} 90",
                "netanvil_latency_seconds_bucket{node_id=\"n1\",le=\"+Inf\"} 90",
                "netanvil_latency_seconds_count{node_id=\"n1\"} 90",
                "netanvil_requests_per_second{node_id=\"n1\"} 950.5",
                "netanvil_target_requests_per_second{node_id=\"n1\"} 1000",
                "netanvil_window_latency_seconds{node_id=\"n1\",quantile=\"0.99\"} 0.047",
                "netanvil_window_service_time_seconds{node_id=\"n1\",quantile=\"0.99\"} 0.04",
                "netanvil_client_saturated{node_id=\"n1\"} 1",
                "netanvil_server_saturated{node_id=\"n1\"} 1",
                "netanvil_workers_behind{node_id=\"n1\"} 2",
                "netanvil_timer_delay_mean_seconds{node_id=\"n1\"} 0.0005",
                "netanvil_spin_ratio{node_id=\"n1\"} 0.25",
                "netanvil_too_few_connections{node_id=\"n1\"} 0",
                "netanvil_connection_wait_mean_seconds{node_id=\"n1\"} 0.0015",
                "netanvil_connection_wait_max_seconds{node_id=\"n1\"} 0.02",
                "netanvil_connection_wait_ratio{node_id=\"n1\"} 0.125",
                "netanvil_service_time_usual_seconds{node_id=\"n1\"} 0.004",
                "netanvil_service_time_mean_seconds{node_id=\"n1\"} 0.008",
                "# HELP netanvil_arbiter_floor_requests_per_second What it is.",
                "# TYPE netanvil_arbiter_floor_requests_per_second gauge",
                "netanvil_arbiter_floor_requests_per_second{node_id=\"n1\"} 7",
                "# TYPE netanvil_arbiter_backoffs_total counter",
            ],
        );
        // What is not known is missing, not 0.
        for name in ["abandoned", "tcp_rtt", "quantile=\"0.9\"", "node_requests"] {
            assert!(!text.contains(name), "{name} is in {text}");
        }
        let without_node = write(Some(&view()), None);
        has(
            &without_node,
            &[
                "netanvil_requests_total 100",
                "netanvil_failures_total{outcome=\"timed_out\"} 3",
            ],
        );
    }

    #[test]
    fn waits_for_connections_are_no_saturation_of_the_client() {
        for (assessment, signal, saturated, too_few) in [
            (
                SaturationAssessment::WaitedForConnections,
                ClientSignal::TooFewConnections,
                0,
                1,
            ),
            (
                SaturationAssessment::ServerSaturated,
                ClientSignal::TooFewConnections,
                0,
                1,
            ),
            (
                SaturationAssessment::BothSaturated,
                ClientSignal::LateStarts,
                1,
                0,
            ),
        ] {
            let mut view = view();
            let saturation = &mut view.window.as_mut().unwrap().saturation;
            saturation.assessment = Some(assessment);
            saturation.client_signals = vec![signal];
            let saturated = format!("netanvil_client_saturated {saturated}");
            let too_few = format!("netanvil_too_few_connections {too_few}");
            has(&write(Some(&view), None), &[&saturated, &too_few]);
        }
    }

    #[test]
    fn agents_have_their_own_labels() {
        let mut view = view();
        view.agents = Some(agents());
        let text = write(Some(&view), Some("leader"));
        has(
            &text,
            &[
                "netanvil_active_nodes{node_id=\"leader\"} 1",
                "netanvil_node_requests_total{node_id=\"b\"} 50",
                "netanvil_node_active{node_id=\"b\"} 0",
                "netanvil_node_requests_per_second{node_id=\"a\"} 450",
                "netanvil_node_requests_per_second{node_id=\"b\"} 0",
                "netanvil_node_window_latency_seconds{node_id=\"a\",quantile=\"0.99\"} 0.045",
            ],
        );
        assert!(!text.contains("node_id=\"b\",quantile"), "{text}");
    }

    #[test]
    fn after_a_test_only_the_counters_remain() {
        let mut view = view();
        view.agents = Some(agents());
        view.end();
        let text = write(Some(&view), None);
        has(
            &text,
            &[
                "netanvil_test_running 0",
                "netanvil_requests_total 100",
                "netanvil_requests_per_second 0",
                "netanvil_target_requests_per_second 0",
                "netanvil_node_active{node_id=\"a\"} 0",
                "netanvil_node_requests_total{node_id=\"a\"} 50",
                "netanvil_node_requests_per_second{node_id=\"a\"} 0",
                "netanvil_latency_seconds_count 90",
                "netanvil_arbiter_backoffs_total 3",
            ],
        );
        for name in ["window", "spin", "saturated", "arbiter_floor"] {
            assert!(!text.contains(&format!("_{name}")), "{name} is in {text}");
        }
    }

    #[test]
    fn a_leader_knows_its_agents_without_a_test() {
        let agent = |id, certificate_until| KnownAgent {
            id,
            certificate_until,
            unknown_uses: 2,
        };
        let text = write_agents(&[agent("a", Some(2_000_000_000)), agent("b", None)]);
        let samples: Vec<_> = text.lines().filter(|l| !l.starts_with('#')).collect();
        let expected = [
            "netanvil_node_certificate_end_timestamp_seconds{node_id=\"a\"} 2000000000",
            "netanvil_node_unknown_uses_total{node_id=\"a\"} 2",
            "netanvil_node_unknown_uses_total{node_id=\"b\"} 2",
        ];
        assert_eq!(samples, expected);
    }

    #[test]
    fn without_a_test_only_the_node_is_known() {
        let text = write(None, Some("n1"));
        let samples: Vec<_> = text.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(samples, ["netanvil_test_running{node_id=\"n1\"} 0"]);
    }

    #[test]
    fn a_name_cannot_forge_a_sample() {
        let text = write(None, Some("a\"} 1\nnetanvil_test_running{node_id=\"\\"));
        let samples = text.lines().filter(|l| !l.starts_with('#')).count();
        assert_eq!(samples, 1);
        let label = "{node_id=\"a\\\"} 1\\nnetanvil_test_running{node_id=\\\"\\\\\"} 0";
        assert!(text.contains(label), "{text}");
    }
}
