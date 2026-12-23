//! Writes the files of all recorders of a test on a thread of its own.
//!
//! Workers must not wait for a disk: their thread also runs the requests. They
//! hand over whole batches through a bounded queue. If it is full, the batch is
//! dropped, and the recorder keeps count of the events that are missing.

use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow_array::RecordBatch;
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{ArrowError, Schema};

/// Batches that can wait for the disk. A full one with all columns takes about
/// 1 MB.
const QUEUE_CAPACITY: usize = 64;

/// How long a recorder waits for its file to be completed. Less than the time
/// that the engine gives its threads to end.
const FINISH_TIMEOUT: Duration = Duration::from_secs(3);

enum Message {
    Batch(Arc<LogFile>, RecordBatch),
    /// Leave nothing in memory.
    Flush(Arc<LogFile>),
    /// Complete the file and confirm it.
    Finish(Arc<LogFile>, flume::Sender<()>),
}

/// The writer thread. It ends when this and all recorders are gone.
#[derive(Clone)]
pub struct EventWriter {
    queue: flume::Sender<Message>,
}

impl EventWriter {
    pub fn spawn() -> std::io::Result<Self> {
        Self::with_capacity(QUEUE_CAPACITY)
    }

    fn with_capacity(capacity: usize) -> std::io::Result<Self> {
        let (queue, messages) = flume::bounded(capacity);
        std::thread::Builder::new()
            .name("netanvil-events".into())
            .spawn(move || {
                for message in messages {
                    match message {
                        Message::Batch(file, batch) => file.write(&batch),
                        Message::Flush(file) => file.flush(),
                        Message::Finish(file, done) => {
                            file.finish();
                            let _ = done.send(());
                        }
                    }
                }
            })?;
        Ok(Self { queue })
    }
}

type Sink = BufWriter<Box<dyn Write + Send>>;

struct LogFile {
    /// `None` once it is complete or could not be written. Only the writer
    /// thread locks it.
    writer: Mutex<Option<StreamWriter<Sink>>>,
    /// Written, but possibly still in the buffer.
    unflushed: AtomicU64,
    written: AtomicU64,
    failed: AtomicU64,
}

impl LogFile {
    fn write(&self, batch: &RecordBatch) {
        self.unflushed
            .fetch_add(batch.num_rows() as u64, Ordering::Relaxed);
        self.attempt(|writer| writer.write(batch));
    }

    fn flush(&self) {
        if self.attempt(|writer| writer.flush()) {
            let rows = self.unflushed.swap(0, Ordering::Relaxed);
            self.written.fetch_add(rows, Ordering::Relaxed);
        }
    }

    fn finish(&self) {
        if self.attempt(|writer| writer.finish()) {
            self.flush();
        }
        self.writer.lock().unwrap().take();
    }

    /// After a failure the end of the file is undefined, so nothing is added to
    /// it any more. Returns whether the action succeeded.
    fn attempt(
        &self,
        action: impl FnOnce(&mut StreamWriter<Sink>) -> Result<(), ArrowError>,
    ) -> bool {
        let mut writer = self.writer.lock().unwrap();
        let result = match &mut *writer {
            Some(writer) => action(writer),
            None => Err(ArrowError::IpcError("the file is closed".into())),
        };
        let Err(error) = result else { return true };
        let rows = self.unflushed.swap(0, Ordering::Relaxed);
        self.failed.fetch_add(rows, Ordering::Relaxed);
        if writer.take().is_some() {
            tracing::error!("cannot write the event log, giving it up: {error}");
        }
        false
    }
}

/// A recorder's end of the queue, for one file.
pub(crate) struct FileHandle {
    queue: flume::Sender<Message>,
    file: Arc<LogFile>,
    /// Events that were handed over.
    sent: u64,
    /// Events that did not fit into the queue.
    dropped: u64,
    /// Lost events that were reported already.
    reported: u64,
    finished: bool,
}

impl FileHandle {
    pub fn new(
        sink: Box<dyn Write + Send>,
        schema: &Schema,
        writer: &EventWriter,
    ) -> Result<Self, ArrowError> {
        let sink = BufWriter::with_capacity(64 * 1024, sink);
        Ok(Self {
            queue: writer.queue.clone(),
            file: Arc::new(LogFile {
                writer: Mutex::new(Some(StreamWriter::try_new(sink, schema)?)),
                unflushed: AtomicU64::new(0),
                written: AtomicU64::new(0),
                failed: AtomicU64::new(0),
            }),
            sent: 0,
            dropped: 0,
            reported: 0,
            finished: false,
        })
    }

    pub fn write(&mut self, batch: RecordBatch) {
        let rows = batch.num_rows() as u64;
        let message = Message::Batch(self.file.clone(), batch);
        match self.queue.try_send(message) {
            Ok(()) => self.sent += rows,
            Err(_) => {
                if self.dropped == 0 {
                    tracing::warn!("the disk is too slow for the event log, dropping events");
                }
                self.dropped += rows;
            }
        }
    }

    pub fn flush(&mut self) {
        // The queue is only full if there is something to do that comes first.
        let _ = self.queue.try_send(Message::Flush(self.file.clone()));
    }

    /// Wait until the file is complete.
    pub fn finish(&mut self) {
        if std::mem::replace(&mut self.finished, true) {
            return;
        }
        let (done_tx, done_rx) = flume::bounded(1);
        let deadline = std::time::Instant::now() + FINISH_TIMEOUT;
        let message = Message::Finish(self.file.clone(), done_tx);
        let sent = self.queue.send_deadline(message, deadline).is_ok();
        if !sent || done_rx.recv_deadline(deadline).is_err() {
            tracing::error!("the event log was not written in time, it is incomplete");
        }
    }

    /// How many more events are missing in the file since the last call.
    pub fn take_lost(&mut self) -> u64 {
        let on_disk = self.file.written.load(Ordering::Relaxed);
        let lost = self.dropped
            + match self.finished {
                // What was not written until now does not count as written.
                true => self.sent - on_disk,
                false => self.file.failed.load(Ordering::Relaxed),
            };
        // Not negative: a file that failed has no more events written.
        let new = lost.saturating_sub(self.reported);
        self.reported += new;
        new
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ArrowEventRecorder, EventSchemaBuilder, TimeAnchor};
    use arrow_ipc::reader::StreamReader;
    use netanvil_types::{EventRecorder, ExecutionResult};
    use std::time::Instant;

    /// A disk that writes only as long as it holds the other end's permits.
    struct Disk {
        permits: flume::Receiver<()>,
        content: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for Disk {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if self.permits.recv().is_err() {
                return Err(std::io::Error::new(std::io::ErrorKind::Other, "disk full"));
            }
            self.content.lock().unwrap().extend(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn record(recorder: &ArrowEventRecorder, n: u64) {
        let now = Instant::now();
        for request_id in 0..n {
            recorder.record(&ExecutionResult {
                request_id,
                intended_time: now,
                sent_time: now,
                actual_time: now,
                dispatch_time: now,
                timing: Default::default(),
                status: Some(200),
                bytes_sent: 0,
                response_size: 0,
                error: None,
                response_headers: None,
                response_body: None,
            });
        }
    }

    type Fixture = (ArrowEventRecorder, flume::Sender<()>, Arc<Mutex<Vec<u8>>>);

    /// Batches of 10 events, of which 4 fit into the queue.
    fn recorder() -> Fixture {
        let (permit_tx, permits) = flume::unbounded();
        let content = Arc::new(Mutex::new(Vec::new()));
        let disk = Disk {
            permits,
            content: content.clone(),
        };
        let schema = EventSchemaBuilder::new("http").batch_size(10).build();
        let writer = EventWriter::with_capacity(4).unwrap();
        let recorder =
            ArrowEventRecorder::with_sink(0, &schema, Box::new(disk), TimeAnchor::now(), &writer)
                .unwrap();
        (recorder, permit_tx, content)
    }

    #[test]
    fn a_disk_that_is_too_slow_does_not_block_the_worker() {
        let (recorder, permits, content) = recorder();
        let started = Instant::now();
        // The first flush blocks the writer.
        record(&recorder, 5);
        recorder.flush();
        record(&recorder, 1000);
        assert!(started.elapsed() < Duration::from_secs(1));
        let lost = recorder.take_lost();
        assert!((900..=1000).contains(&lost), "{lost}");
        assert_eq!(lost % 10, 0, "whole batches");
        assert_eq!(recorder.take_lost(), 0, "reported once");

        // What did not get lost is in the file.
        (0..100).for_each(|_| permits.send(()).unwrap());
        recorder.finish();
        assert_eq!(recorder.take_lost(), 0);
        let content = content.lock().unwrap();
        let batches = StreamReader::try_new(&content[..], None).unwrap();
        let rows: usize = batches.map(|batch| batch.unwrap().num_rows()).sum();
        assert_eq!(rows as u64, 1005 - lost);
    }

    #[test]
    fn events_that_cannot_be_written_are_missing() {
        let (recorder, permits, _) = recorder();
        drop(permits);
        record(&recorder, 25);
        recorder.finish();
        assert_eq!(recorder.take_lost(), 25);
    }

    #[test]
    fn a_disk_that_hangs_does_not_block_the_end_of_the_test() {
        let (recorder, permits, _) = recorder();
        record(&recorder, 25);
        recorder.finish();
        assert_eq!(recorder.take_lost(), 25);
        drop(permits);
    }
}
