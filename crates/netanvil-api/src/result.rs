//! From what the engine knows about a test to what is said about it.

use netanvil_core::ProgressUpdate;
use netanvil_core::TestResult;
use netanvil_metrics::LatencyBuckets;
use netanvil_proto::cluster::{NodeResult, Tally};
use netanvil_proto::live::Window;
use netanvil_proto::result::{Figures, SaturationSection, Totals};
use netanvil_proto::{LiveView, ResultDocument};
use netanvil_types::Verdict;

/// The exact totals, as a leader wants them.
pub fn node_result(r: &TestResult) -> NodeResult {
    NodeResult {
        duration_secs: r.duration.as_secs_f64(),
        last_sent_secs: r.last_sent.as_secs_f64(),
        workers: r.workers,
        tally: Tally {
            counts: r.counts,
            backpressure_drops: r.saturation.backpressure_drops,
            abandoned_requests: Some(r.abandoned_requests),
            packets: r.packets(),
            histograms: r.histograms.clone(),
            latency_overflow_count: Some(r.latency_overflow_count),
            header_counts: r.response_header_values.clone(),
            stuck_threads: Some(r.stuck_threads as u64),
            first_errors: r.first_errors.clone(),
        },
        saturation: r.saturation.clone(),
        is_partial: false,
    }
}

/// The result as programs read it. `error` says why it is not that of the whole test, if
/// the result does not say so itself.
pub fn document(r: &TestResult, error: Option<String>, verdict: Option<Verdict>) -> ResultDocument {
    ResultDocument {
        error: error.or_else(|| r.incomplete.clone()),
        figures: Figures::of_node(&node_result(r), r.warnings.clone()),
        notes: match verdict {
            Some(_) => Vec::new(),
            None => r.rate_warnings.clone(),
        },
        verdict,
        ..Default::default()
    }
}

/// How the test is going.
pub(crate) fn live_view(update: &ProgressUpdate) -> LiveView {
    let info = &update.saturation;
    LiveView {
        elapsed_secs: update.elapsed.as_secs_f64(),
        remaining_secs: update.remaining.as_secs_f64(),
        target_rps: update.target_rps,
        totals: Totals::new(
            &update.counts,
            &update.first_errors,
            &update.packets,
            update.backpressure_drops,
            None,
        ),
        window: Some(Window::new(
            &update.window,
            info.in_flight_count,
            info.in_flight_capacity,
            SaturationSection::of(info),
        )),
        agents: None,
        latencies: update.latencies.clone(),
        controller_state: update.controller_state.clone(),
    }
}

/// The test has ended. Its counters now include what happened after the last window, so
/// that they agree with the result.
pub(crate) fn end(view: &mut LiveView, result: &TestResult) {
    view.end();
    view.totals = Figures::of_node(&node_result(result), Vec::new()).totals;
    view.latencies = LatencyBuckets::of(&result.histograms.response_time);
}
