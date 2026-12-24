//! Arrow IPC event recorder.
//!
//! Writes per-request events as Arrow record batches to a streaming IPC file.
//! One instance per I/O worker core. Uses interior mutability (`RefCell`)
//! following the same pattern as `HdrMetricsCollector`.

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use arrow_array::builder::{BooleanBuilder, StringBuilder, UInt16Builder, UInt64Builder};
use arrow_array::RecordBatch;
use arrow_schema::Schema;
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};

use netanvil_types::{ClientError, EventRecorder, ExecutionError, ExecutionResult, Outcome};

use crate::anchor::TimeAnchor;
use crate::schema::{ConstantValue, EventSchema};
use crate::writer::{Disk, EventWriter, FileHandle};

/// The name of the file of a worker's log.
fn file_name(core_id: usize) -> String {
    format!("events_core_{core_id}.arrow")
}

/// The name of a log file that `dir` already has, if any. A test must not use
/// such a directory: its files would replace some of the earlier ones and leave
/// the others, which would then look like its own.
pub fn existing_log(dir: &Path) -> std::io::Result<Option<OsString>> {
    let mut found = None;
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        let number = name.to_str().and_then(|name| {
            let name = name.strip_prefix("events_core_")?;
            name.strip_suffix(".arrow")
        });
        if number.is_some_and(|n| n.parse::<usize>().is_ok()) {
            // The first of them, so that the message is always the same.
            found = found.into_iter().chain([name]).min();
        }
    }
    Ok(found)
}

/// Column builders for the common (always-present) fields.
struct CommonBuilders {
    request_id: UInt64Builder,
    core_id: UInt16Builder,
    timestamp_us: UInt64Builder,
    status: UInt16Builder,
    protocol: StringBuilder,
    warmup: BooleanBuilder,
}

/// Column builders for optional field groups.
struct OptionalBuilders {
    // Coordinated omission
    intended_us: Option<UInt64Builder>,
    timer_delay_us: Option<UInt64Builder>,
    worker_delay_us: Option<UInt64Builder>,
    task_delay_us: Option<UInt64Builder>,
    // Timing
    dns_us: Option<UInt64Builder>,
    tcp_us: Option<UInt64Builder>,
    tls_us: Option<UInt64Builder>,
    ttfb_us: Option<UInt64Builder>,
    transfer_us: Option<UInt64Builder>,
    total_us: Option<UInt64Builder>,
    // Bytes
    bytes_sent: Option<UInt64Builder>,
    response_size: Option<UInt64Builder>,
    // Errors
    is_error: Option<BooleanBuilder>,
    error_kind: Option<StringBuilder>,
}

/// Per-core Arrow IPC event recorder.
///
/// Accumulates per-request records in typed Arrow builders and periodically
/// hands them as record batches to the [`EventWriter`], which writes them to an
/// IPC stream file.
pub struct ArrowEventRecorder {
    /// The worker this recorder belongs to.
    core_id: u16,
    file: RefCell<FileHandle>,
    common: RefCell<CommonBuilders>,
    optional: RefCell<OptionalBuilders>,
    header_builders: RefCell<Vec<StringBuilder>>,
    constant_builders: RefCell<Vec<ConstantBuilder>>,
    schema: Arc<Schema>,
    anchor: TimeAnchor,
    protocol: String,
    error_status_threshold: u16,
    sample_rate: f64,
    sample_rng: RefCell<SmallRng>,
    batch_size: usize,
    rows_buffered: Cell<usize>,
    // Schema flags (cached from EventSchema)
    include_co: bool,
    include_timing: bool,
    include_bytes: bool,
    include_errors: bool,
    // Header extraction config
    header_names: Vec<String>,
    // Constant values
    constant_values: Vec<ConstantValue>,
}

enum ConstantBuilder {
    Str(StringBuilder),
    U64(UInt64Builder),
}

impl ArrowEventRecorder {
    /// Create a new recorder for the given core, writing to `{output_dir}/events_core_{core_id}.arrow`.
    /// The file must not exist yet.
    pub fn new(
        core_id: usize,
        schema: &EventSchema,
        output_dir: &str,
        anchor: TimeAnchor,
        writer: &EventWriter,
    ) -> std::io::Result<Self> {
        std::fs::create_dir_all(output_dir)?;
        let path = Path::new(output_dir).join(file_name(core_id));
        let file = std::fs::File::create_new(&path)
            .map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
        Self::with_disk(core_id, schema, Box::new(file), anchor, writer)
    }

    pub(crate) fn with_disk(
        core_id: usize,
        schema: &EventSchema,
        disk: Box<dyn Disk>,
        anchor: TimeAnchor,
        writer: &EventWriter,
    ) -> std::io::Result<Self> {
        let file = FileHandle::new(disk, &schema.arrow_schema, writer)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;

        let bs = schema.batch_size;

        let common = CommonBuilders {
            request_id: UInt64Builder::with_capacity(bs),
            core_id: UInt16Builder::with_capacity(bs),
            timestamp_us: UInt64Builder::with_capacity(bs),
            status: UInt16Builder::with_capacity(bs),
            protocol: StringBuilder::with_capacity(bs, schema.protocol.len() * bs),
            warmup: BooleanBuilder::with_capacity(bs),
        };

        let optional = OptionalBuilders {
            intended_us: schema.include_co.then(|| UInt64Builder::with_capacity(bs)),
            timer_delay_us: schema.include_co.then(|| UInt64Builder::with_capacity(bs)),
            worker_delay_us: schema.include_co.then(|| UInt64Builder::with_capacity(bs)),
            task_delay_us: schema.include_co.then(|| UInt64Builder::with_capacity(bs)),
            dns_us: schema
                .include_timing
                .then(|| UInt64Builder::with_capacity(bs)),
            tcp_us: schema
                .include_timing
                .then(|| UInt64Builder::with_capacity(bs)),
            tls_us: schema
                .include_timing
                .then(|| UInt64Builder::with_capacity(bs)),
            ttfb_us: schema
                .include_timing
                .then(|| UInt64Builder::with_capacity(bs)),
            transfer_us: schema
                .include_timing
                .then(|| UInt64Builder::with_capacity(bs)),
            total_us: schema
                .include_timing
                .then(|| UInt64Builder::with_capacity(bs)),
            bytes_sent: schema
                .include_bytes
                .then(|| UInt64Builder::with_capacity(bs)),
            response_size: schema
                .include_bytes
                .then(|| UInt64Builder::with_capacity(bs)),
            is_error: schema
                .include_errors
                .then(|| BooleanBuilder::with_capacity(bs)),
            error_kind: schema
                .include_errors
                .then(|| StringBuilder::with_capacity(bs, 8 * bs)),
        };

        let header_builders = schema
            .header_columns
            .iter()
            .map(|_| StringBuilder::with_capacity(bs, 16 * bs))
            .collect();

        let header_names = schema
            .header_columns
            .iter()
            .map(|h| h.header_name.clone())
            .collect();

        let constant_values: Vec<ConstantValue> = schema
            .constant_columns
            .iter()
            .map(|c| c.value.clone())
            .collect();

        let constant_builders = constant_values
            .iter()
            .map(|v| match v {
                ConstantValue::Str(_) => {
                    ConstantBuilder::Str(StringBuilder::with_capacity(bs, 32 * bs))
                }
                ConstantValue::U64(_) => ConstantBuilder::U64(UInt64Builder::with_capacity(bs)),
            })
            .collect();

        // Seed RNG from core_id for deterministic-per-core sampling
        let sample_rng = SmallRng::seed_from_u64(core_id as u64 ^ 0xDEADBEEF_CAFEBABE);

        Ok(Self {
            core_id: core_id as u16,
            file: RefCell::new(file),
            common: RefCell::new(common),
            optional: RefCell::new(optional),
            header_builders: RefCell::new(header_builders),
            constant_builders: RefCell::new(constant_builders),
            schema: schema.arrow_schema.clone(),
            anchor,
            protocol: schema.protocol.clone(),
            error_status_threshold: schema.error_status_threshold,
            sample_rate: schema.sample_rate,
            sample_rng: RefCell::new(sample_rng),
            batch_size: schema.batch_size,
            rows_buffered: Cell::new(0),
            include_co: schema.include_co,
            include_timing: schema.include_timing,
            include_bytes: schema.include_bytes,
            include_errors: schema.include_errors,
            header_names,
            constant_values,
        })
    }

    fn flush_batch(&self) {
        if self.rows_buffered.get() == 0 {
            return;
        }

        let mut common = self.common.borrow_mut();
        let mut optional = self.optional.borrow_mut();
        let mut header_builders = self.header_builders.borrow_mut();
        let mut constant_builders = self.constant_builders.borrow_mut();

        let mut columns: Vec<Arc<dyn arrow_array::Array>> = Vec::new();

        // Common columns (must match schema field order)
        columns.push(Arc::new(common.request_id.finish()));
        columns.push(Arc::new(common.core_id.finish()));
        columns.push(Arc::new(common.timestamp_us.finish()));
        columns.push(Arc::new(common.status.finish()));
        columns.push(Arc::new(common.protocol.finish()));
        columns.push(Arc::new(common.warmup.finish()));

        // Coordinated omission
        if let Some(ref mut b) = optional.intended_us {
            columns.push(Arc::new(b.finish()));
        }
        if let Some(ref mut b) = optional.timer_delay_us {
            columns.push(Arc::new(b.finish()));
        }
        if let Some(ref mut b) = optional.worker_delay_us {
            columns.push(Arc::new(b.finish()));
        }
        if let Some(ref mut b) = optional.task_delay_us {
            columns.push(Arc::new(b.finish()));
        }

        // Timing
        if let Some(ref mut b) = optional.dns_us {
            columns.push(Arc::new(b.finish()));
        }
        if let Some(ref mut b) = optional.tcp_us {
            columns.push(Arc::new(b.finish()));
        }
        if let Some(ref mut b) = optional.tls_us {
            columns.push(Arc::new(b.finish()));
        }
        if let Some(ref mut b) = optional.ttfb_us {
            columns.push(Arc::new(b.finish()));
        }
        if let Some(ref mut b) = optional.transfer_us {
            columns.push(Arc::new(b.finish()));
        }
        if let Some(ref mut b) = optional.total_us {
            columns.push(Arc::new(b.finish()));
        }

        // Bytes
        if let Some(ref mut b) = optional.bytes_sent {
            columns.push(Arc::new(b.finish()));
        }
        if let Some(ref mut b) = optional.response_size {
            columns.push(Arc::new(b.finish()));
        }

        // Errors
        if let Some(ref mut b) = optional.is_error {
            columns.push(Arc::new(b.finish()));
        }
        if let Some(ref mut b) = optional.error_kind {
            columns.push(Arc::new(b.finish()));
        }

        // Header columns
        for b in header_builders.iter_mut() {
            columns.push(Arc::new(b.finish()));
        }

        // Constant columns
        for b in constant_builders.iter_mut() {
            match b {
                ConstantBuilder::Str(sb) => columns.push(Arc::new(sb.finish())),
                ConstantBuilder::U64(ub) => columns.push(Arc::new(ub.finish())),
            }
        }

        let batch = RecordBatch::try_new(self.schema.clone(), columns)
            .expect("column/schema mismatch in event recorder");

        self.file.borrow_mut().write(batch);
        self.rows_buffered.set(0);
    }
}

impl EventRecorder for ArrowEventRecorder {
    fn record(&self, result: &ExecutionResult, warmup: bool) {
        // Sampling check
        if self.sample_rate < 1.0 {
            let r: f64 = self.sample_rng.borrow_mut().gen();
            if r >= self.sample_rate {
                return;
            }
        }

        let timestamp_us = self.anchor.to_epoch_us(result.actual_time);

        // Common columns
        {
            let mut c = self.common.borrow_mut();
            c.request_id.append_value(result.request_id);
            c.core_id.append_value(self.core_id);
            c.timestamp_us.append_value(timestamp_us);
            c.status.append_value(result.status.unwrap_or(0));
            c.protocol.append_value(&self.protocol);
            c.warmup.append_value(warmup);
        }

        // Optional column groups
        {
            let mut o = self.optional.borrow_mut();

            if self.include_co {
                let intended_us = self.anchor.to_epoch_us(result.intended_time);
                // Rounded before they are subtracted, so that the parts still add up.
                let ready_us = self.anchor.to_epoch_us(result.sent_time).max(intended_us);
                let dispatch_us = self.anchor.to_epoch_us(result.dispatch_time);
                o.intended_us.as_mut().unwrap().append_value(intended_us);
                o.timer_delay_us
                    .as_mut()
                    .unwrap()
                    .append_value(ready_us - intended_us);
                o.worker_delay_us
                    .as_mut()
                    .unwrap()
                    .append_value(timestamp_us.saturating_sub(ready_us));
                o.task_delay_us
                    .as_mut()
                    .unwrap()
                    .append_value(dispatch_us.saturating_sub(timestamp_us));
            }

            if self.include_timing {
                o.dns_us
                    .as_mut()
                    .unwrap()
                    .append_value(result.timing.dns_lookup.as_micros() as u64);
                o.tcp_us
                    .as_mut()
                    .unwrap()
                    .append_value(result.timing.tcp_connect.as_micros() as u64);
                o.tls_us
                    .as_mut()
                    .unwrap()
                    .append_value(result.timing.tls_handshake.as_micros() as u64);
                o.ttfb_us
                    .as_mut()
                    .unwrap()
                    .append_value(result.timing.time_to_first_byte.as_micros() as u64);
                o.transfer_us
                    .as_mut()
                    .unwrap()
                    .append_value(result.timing.content_transfer.as_micros() as u64);
                o.total_us
                    .as_mut()
                    .unwrap()
                    .append_value(result.timing.total.as_micros() as u64);
            }

            if self.include_bytes {
                o.bytes_sent
                    .as_mut()
                    .unwrap()
                    .append_value(result.bytes_sent);
                o.response_size
                    .as_mut()
                    .unwrap()
                    .append_value(result.response_size);
            }

            if self.include_errors {
                let is_error = result.outcome(self.error_status_threshold) != Outcome::Success;
                o.is_error.as_mut().unwrap().append_value(is_error);
                o.error_kind
                    .as_mut()
                    .unwrap()
                    .append_value(error_kind_str(&result.error));
            }
        }

        // Header columns
        if !self.header_names.is_empty() {
            let mut hb = self.header_builders.borrow_mut();
            for (i, header_name) in self.header_names.iter().enumerate() {
                let value = result
                    .response_headers
                    .as_ref()
                    .and_then(|headers| {
                        headers
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(header_name))
                    })
                    .map(|(_, v)| v.as_str());
                match value {
                    Some(v) => hb[i].append_value(v),
                    None => hb[i].append_null(),
                }
            }
        }

        // Constant columns
        if !self.constant_values.is_empty() {
            let mut cb = self.constant_builders.borrow_mut();
            for (i, val) in self.constant_values.iter().enumerate() {
                match (&mut cb[i], val) {
                    (ConstantBuilder::Str(b), ConstantValue::Str(s)) => b.append_value(s),
                    (ConstantBuilder::U64(b), ConstantValue::U64(v)) => b.append_value(*v),
                    _ => unreachable!("constant builder/value type mismatch"),
                }
            }
        }

        let count = self.rows_buffered.get() + 1;
        self.rows_buffered.set(count);
        if count >= self.batch_size {
            self.flush_batch();
        }
    }

    fn flush(&self) {
        self.flush_batch();
    }

    fn finish(&self) {
        self.flush_batch();
        self.file.borrow_mut().finish();
    }

    fn take_lost(&self) -> u64 {
        self.file.borrow_mut().take_lost()
    }
}

impl Drop for ArrowEventRecorder {
    fn drop(&mut self) {
        self.finish();
    }
}

fn error_kind_str(err: &Option<ExecutionError>) -> &'static str {
    match err {
        None => "",
        Some(ExecutionError::Connect(_)) => "connect",
        Some(ExecutionError::Timeout | ExecutionError::TimedOut(_)) => "timeout",
        Some(ExecutionError::Http(_)) => "http",
        Some(ExecutionError::Tls(_)) => "tls",
        Some(ExecutionError::Protocol(_)) => "protocol",
        Some(ExecutionError::Client(e)) => match e {
            ClientError::PoolExhausted { .. } => "pool_exhausted",
            ClientError::GaveUp { .. } => "gave_up",
            ClientError::PortsExhausted(_) => "ports_exhausted",
            ClientError::FdsExhausted(_) => "fds_exhausted",
            ClientError::InvalidRequest(_) => "invalid_request",
            ClientError::Panicked(_) => "panicked",
        },
        Some(ExecutionError::Other(_)) => "other",
    }
}
