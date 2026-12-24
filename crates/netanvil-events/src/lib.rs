//! Per-request event logging for netanvil-rs.
//!
//! Streams per-request records to Arrow IPC files for post-test statistical
//! analysis. One file per I/O worker core. A thread that they share writes the
//! files, so that workers do not wait for the disk.
//!
//! # Usage
//!
//! ```ignore
//! use netanvil_events::{EventSchemaBuilder, TimeAnchor};
//!
//! let schema = EventSchemaBuilder::new("http")
//!     .with_all()
//!     .sample_rate(0.01)
//!     .build();
//!
//! let anchor = TimeAnchor::now();
//! // Creates a file for each of 4 cores.
//! let (factory, files) = schema.into_factory("/tmp/events".into(), anchor, 4)?;
//! files.keep(); // once the test starts
//!
//! // Per core:
//! let recorder = factory(0); // core 0
//! ```

pub mod anchor;
pub mod recorder;
pub mod schema;
pub mod writer;

pub use anchor::TimeAnchor;
pub use recorder::{existing_log, ArrowEventRecorder};
pub use schema::{EventRecorderFactory, EventSchema, EventSchemaBuilder, LogFiles};
pub use writer::EventWriter;
