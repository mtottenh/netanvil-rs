//! Control-plane trace recording.
//!
//! Records per-tick controller decisions to a structured file for post-test
//! analysis and replay. The trace captures the full decision context at each
//! tick: input metrics (opaque), per-constraint evaluations (dynamic
//! key-value state), arbiter-level policy decisions, and the final rate.
//!
//! The trace format is deliberately agnostic to specific metrics or constraint
//! types. Input metrics are serialized as an opaque blob (for replay).
//! Per-constraint state flows through the generic `constraint_state()` export
//! that each constraint type fills with its own relevant internals.
//!
//! ## Design: enum, not trait
//!
//! The recorder is an enum (`TraceRecorder`) rather than a trait object. The
//! set of backends is closed (JSONL, future Arrow), and the recorder must be
//! constructible from serializable config (a path string in `TestConfig`)
//! because tests can arrive via HTTP API in distributed daemon mode.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use netanvil_types::RateConfig;
use serde::{Deserialize, Serialize};

use super::constraint::ConstraintClass;

// ---------------------------------------------------------------------------
// Per-constraint evaluation record
// ---------------------------------------------------------------------------

/// What a constraint did this tick.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Participation {
    /// The constraint did not limit the rate.
    Abstained { severity: f64 },
    /// The constraint asked for no more than `desired_rate`.
    Active {
        severity: f64,
        desired_rate: f64,
        is_binding: bool,
    },
    /// The constraint took no part: not active during warmup, or without data
    /// and configured to be ignored then.
    Inactive,
}

/// One constraint's evaluation and state for a single tick.
///
/// Generic over constraint type: `state` carries whatever the constraint exports.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationRecord {
    pub id: String,
    pub class: ConstraintClass,
    pub participation: Participation,
    /// Dynamic key-value state from `Constraint::state()`.
    /// Contents depend on the constraint type — the trace is agnostic.
    pub state: Vec<(String, f64)>,
}

// ---------------------------------------------------------------------------
// Arbiter-level decision record
// ---------------------------------------------------------------------------

/// Arbiter policy state for a single tick.
///
/// These are structural fields of the arbiter's design (ceiling, floor,
/// cooldown), not metric-domain concepts — safe to name explicitly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArbiterRecord {
    /// `"warmup"` or `"active"`.
    pub phase: String,
    /// Rate selected from the constraints, before rate-of-change limits and
    /// bounds.
    pub composition_rate: f64,
    /// What limited the rate (`None` if it grew freely). A constraint id, or
    /// `no-completions` when the target has stopped answering.
    pub binding: Option<String>,
    /// Current progressive ceiling.
    pub ceiling: f64,
    /// Current known-good floor; `None` while no rate is proven.
    pub floor: Option<f64>,
    /// Time until increases are allowed again after a backoff.
    pub cooldown_remaining_secs: f64,
    /// Whether a new backoff began in this tick.
    pub backoff_engaged: bool,
    /// Rate at which the target tends to fail, if it has failed.
    pub failure_rate: Option<f64>,
    /// Number of backoffs since test start.
    pub backoff_count: u32,
}

// ---------------------------------------------------------------------------
// Tick record (the top-level trace entry)
// ---------------------------------------------------------------------------

/// Full per-tick control-plane record.
///
/// Captures the controller's input, per-constraint evaluations, arbiter
/// decisions, and output — everything needed for post-test analysis and
/// replay through a different controller configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TickRecord {
    pub tick: u32,

    // ── Input ──
    // Full metrics summary, serialized as-is. The trace doesn't interpret
    // this — it's an opaque blob for replay. Analysis tools use the
    // per-constraint state (below) for observability, not the raw input.
    pub metrics: serde_json::Value,

    // ── Per-constraint evaluations ──
    pub evaluations: Vec<EvaluationRecord>,
    pub abstainer_count: u32,

    // ── Arbiter decisions ──
    pub arbiter: ArbiterRecord,

    // ── Output ──
    /// Rate at the start of this tick (before the controller acted).
    pub previous_rps: f64,
    /// Rate at the end of this tick (the controller's decision).
    pub target_rps: f64,
}

// ---------------------------------------------------------------------------
// The file of a test that has not started
// ---------------------------------------------------------------------------

/// The trace file of a test, which is left as it was until the test starts.
/// Dropping this removes the file again if it did not exist before.
///
/// Open it before the controller, and call [`start`](Self::start) once the test
/// starts.
#[must_use = "a new file is removed when this is dropped"]
pub struct TraceFile(Option<OpenTrace>);

struct OpenTrace {
    path: PathBuf,
    file: File,
    created: bool,
}

impl TraceFile {
    /// Nothing is held if this rate is not traced, or if the path is not one of
    /// a file that can be written: the recorder says why.
    pub fn open(rate: &RateConfig, path: Option<&str>) -> Self {
        // Only this controller writes one.
        match (rate, path) {
            (RateConfig::Adaptive { .. }, Some(path)) => Self(OpenTrace::new(Path::new(path))),
            _ => Self(None),
        }
    }

    /// The test starts: the file stays, and has only what is written from now
    /// on.
    pub fn start(mut self) {
        let Some(open) = self.0.take() else { return };
        if let Err(e) = open.file.set_len(0) {
            let path = open.path.display();
            tracing::warn!("cannot empty the control trace '{path}': {e}");
        }
    }
}

impl OpenTrace {
    fn new(path: &Path) -> Option<Self> {
        // A pipe or a device has nothing to keep, and opening it can block.
        if std::fs::metadata(path).is_ok_and(|m| !m.is_file()) {
            return None;
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let _ = std::fs::create_dir_all(parent);
        }
        let (file, created) = match File::create_new(path) {
            Ok(file) => (file, true),
            Err(_) => (File::options().write(true).open(path).ok()?, false),
        };
        Some(Self {
            path: path.into(),
            file,
            created,
        })
    }
}

impl Drop for TraceFile {
    fn drop(&mut self) {
        let Some(open) = self.0.take().filter(|open| open.created) else {
            return;
        };
        // Not whatever has taken its place meanwhile.
        let same = open.file.metadata().and_then(|ours| {
            let there = std::fs::symlink_metadata(&open.path)?;
            Ok((ours.dev(), ours.ino()) == (there.dev(), there.ino()))
        });
        if same.unwrap_or(false) {
            if let Err(e) = std::fs::remove_file(&open.path) {
                let path = open.path.display();
                tracing::warn!("cannot remove the unused {path}: {e}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// TraceRecorder enum
// ---------------------------------------------------------------------------

/// Runtime trace recorder. Constructed from a path string at execution time.
///
/// Uses an enum (not a trait object) because:
/// - The set of backends is closed (JSONL, future Arrow)
/// - Must be constructible from serializable config (path in `TestConfig`)
/// - Zero-size `Noop` variant eliminates all overhead when disabled
pub enum TraceRecorder {
    /// No recording — zero cost.
    Noop,
    /// JSON Lines: one JSON object per tick.
    Jsonl(JsonlTraceRecorder),
}

impl TraceRecorder {
    /// Construct a recorder from a file path. Format is inferred from
    /// the file extension (`.arrow`/`.ipc` → Arrow in the future,
    /// everything else → JSONL).
    pub fn from_path(path: &str) -> std::io::Result<Self> {
        // Future: match on extension for Arrow support
        Ok(Self::Jsonl(JsonlTraceRecorder::new(path)?))
    }

    /// Whether recording is active. When false, the arbiter skips trace
    /// assembly entirely (avoids allocating per-constraint state vecs).
    #[inline]
    pub fn is_enabled(&self) -> bool {
        !matches!(self, Self::Noop)
    }

    /// Record a single tick.
    pub fn record(&mut self, tick: &TickRecord) {
        match self {
            Self::Noop => {}
            Self::Jsonl(r) => r.record(tick),
        }
    }

    /// Write what is buffered. Fails if any tick could not be written.
    pub fn finish(&mut self) -> Result<(), String> {
        match self {
            Self::Noop => Ok(()),
            Self::Jsonl(r) => r.finish(),
        }
    }
}

// ---------------------------------------------------------------------------
// JsonlTraceRecorder
// ---------------------------------------------------------------------------

/// Writes one JSON object per tick to a JSON Lines file.
///
/// Readable by Python, Polars (`read_ndjson`), jq, DuckDB.
/// Typical size: ~200 bytes/tick → 100 Hz × 1 hr ≈ 70 MB.
pub struct JsonlTraceRecorder {
    path: String,
    writer: BufWriter<std::fs::File>,
    /// Why the file is not complete.
    error: Option<std::io::Error>,
}

impl JsonlTraceRecorder {
    /// Create a new recorder writing to the given path, from its beginning.
    /// Creates parent directories if needed. What an existing file has is left
    /// until [`TraceFile::start`] empties it.
    pub fn new(path: &str) -> std::io::Result<Self> {
        if let Some(parent) = std::path::Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut options = std::fs::OpenOptions::new();
        let file = options
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(Self {
            path: path.into(),
            writer: BufWriter::with_capacity(64 * 1024, file),
            error: None,
        })
    }

    fn record(&mut self, tick: &TickRecord) {
        // After a gap or half a line, the rest would be misleading.
        if self.error.is_some() {
            return;
        }
        let written = serde_json::to_writer(&mut self.writer, tick)
            .map_err(std::io::Error::from)
            .and_then(|()| self.writer.write_all(b"\n"));
        if let Err(e) = written {
            tracing::warn!("cannot write the control trace '{}': {e}", self.path);
            self.error = Some(e);
        }
    }

    fn finish(&mut self) -> Result<(), String> {
        let flushed = self.writer.flush();
        match self.error.take().map_or(flushed, Err) {
            Ok(()) => Ok(()),
            Err(e) => Err(format!(
                "the control trace '{}' is incomplete: {e}",
                self.path
            )),
        }
    }
}
