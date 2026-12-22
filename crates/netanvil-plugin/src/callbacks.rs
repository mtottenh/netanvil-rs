//! Failures of plugin functions that produce no request.

use std::time::{Duration, Instant};

use crate::error::{PluginError, Result};

/// Keeps the failure of a callback until `generate()` can report it.
///
/// A worker delivers all responses that have arrived before it generates the
/// next request, and does nothing else in between, so the time limit applies
/// to all of those calls together.
#[derive(Default)]
pub struct Callbacks {
    failure: Option<PluginError>,
    spent: Duration,
}

impl Callbacks {
    /// Deliver a response, unless an earlier callback has failed.
    pub fn on_response(&mut self, limit: Duration, call: impl FnOnce() -> Result<()>) {
        if self.failure.is_some() {
            return;
        }
        let start = Instant::now();
        self.failure = call().err();
        self.spent += start.elapsed();
        if self.failure.is_none() && self.spent > limit {
            self.failure = Some(PluginError::TimeLimit {
                call: "on_response() for the responses since the last request",
                limit,
            });
        }
    }

    /// Record the result of another callback.
    pub fn record(&mut self, result: Result<()>) {
        self.failure = self.failure.take().or(result.err());
    }

    /// To be called before every request. Fails once for the first failure
    /// since the previous one.
    pub fn check(&mut self) -> Result<()> {
        self.spent = Duration::ZERO;
        self.failure.take().map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_millis(50);

    #[test]
    fn the_first_failure_is_reported_once() {
        let mut callbacks = Callbacks::default();
        callbacks.record(Ok(()));
        assert!(callbacks.check().is_ok());
        callbacks.on_response(LIMIT, || Err(PluginError::Init("first".into())));
        callbacks.on_response(LIMIT, || panic!("called after a failure"));
        callbacks.record(Err(PluginError::Init("second".into())));
        assert!(callbacks.check().unwrap_err().to_string().contains("first"));
        assert!(callbacks.check().is_ok());
    }

    /// A thousand waiting responses must not take a thousand times the limit.
    #[test]
    fn slow_responses_share_the_limit() {
        let mut callbacks = Callbacks::default();
        for _ in 0..2 {
            let mut calls = 0;
            for _ in 0..1000 {
                callbacks.on_response(LIMIT, || {
                    calls += 1;
                    std::thread::sleep(LIMIT / 4);
                    Ok(())
                });
            }
            assert!(calls <= 5, "{calls}");
            assert!(callbacks.check().is_err());
        }
        // Requests in between start the time again.
        callbacks.on_response(LIMIT * 100, || {
            std::thread::sleep(LIMIT);
            Ok(())
        });
        assert!(callbacks.check().is_ok());
        assert_eq!(callbacks.spent, Duration::ZERO);
    }
}
