//! Services of the program that run while a test does.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A process that is stopped at the end of the test.
pub struct Running {
    pub process: Child,
    log: Arc<Mutex<String>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Running {
    pub fn start(command: &mut Command) -> Self {
        let mut process = command
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        let (output, copy) = (process.stderr.take().unwrap(), log.clone());
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                *copy.lock().unwrap() += &(line + "\n");
            }
        });
        Self { process, log }
    }

    pub fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    /// Wait until the log contains this.
    #[allow(dead_code)] // Not every test needs it.
    pub fn says(&self, expected: &str) {
        let started = Instant::now();
        while !self.log().contains(expected) {
            let log = self.log();
            assert!(started.elapsed() < Duration::from_secs(30), "{log}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Where a service listens, once the log says so.
    pub fn addr(&self, service: &str) -> String {
        let started = Instant::now();
        loop {
            let log = self.log();
            let line = log
                .lines()
                .find(|l| l.contains(&format!("{service} listening")));
            if let Some(line) = line {
                let addr = line.split("addr=").nth(1).unwrap();
                return addr.split_whitespace().next().unwrap().into();
            }
            assert!(started.elapsed() < Duration::from_secs(30), "{log}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
