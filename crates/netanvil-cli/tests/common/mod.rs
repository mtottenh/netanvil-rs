//! Running a program that might not end.

use std::io::{Error, ErrorKind, Read, Result};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(30);

pub trait OutputInTime {
    /// Like [`Command::output`], but the program is killed and an error is
    /// returned if it takes longer than half a minute.
    fn output_in_time(&mut self) -> Result<Output>;
}

impl OutputInTime for Command {
    fn output_in_time(&mut self) -> Result<Output> {
        let start = Instant::now();
        self.stdin(Stdio::null());
        self.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut process = self.spawn()?;
        let stdout = collect(process.stdout.take().unwrap());
        let stderr = collect(process.stderr.take().unwrap());
        let status = loop {
            if let Some(status) = process.try_wait()? {
                break status;
            }
            if start.elapsed() > LIMIT {
                process.kill()?;
                process.wait()?;
                let message = format!("still running after {LIMIT:?}: {self:?}");
                return Err(Error::new(ErrorKind::TimedOut, message));
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        Ok(Output {
            status,
            stdout: stdout.join().unwrap(),
            stderr: stderr.join().unwrap(),
        })
    }
}

/// Read in the background, so that the program never waits for it.
fn collect(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
}
