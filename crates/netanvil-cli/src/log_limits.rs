//! What limits the log. Whatever others make the program say, it must not fill the disk:
//! neither with long lines nor with many of them.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use tracing::callsite::Identifier;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format;
use tracing_subscriber::fmt::time::{FormatTime, SystemTime};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

use crate::stderr;

/// The longest line. Errors can be longer. Then the API has the rest.
pub const LONGEST_LINE: usize = 8 * 1024;

/// How often the same place in the program can say something within [`PERIOD`].
pub const MOST_LINES: u32 = 1000;

pub const PERIOD: Duration = Duration::from_secs(60);

/// A line as it is written, if it is too long.
pub fn shortened(line: &[u8]) -> Option<Vec<u8>> {
    if line.len() <= LONGEST_LINE {
        return None;
    }
    let mut end = LONGEST_LINE;
    // Not within a character.
    while end > 0 && line[end] & 0b1100_0000 == 0b1000_0000 {
        end -= 1;
    }
    let more = format!("... ({} more bytes)\n", line.len() - end);
    Some([&line[..end], more.as_bytes()].concat())
}

/// Leaves out what the same place in the program says too often.
#[derive(Default)]
pub struct Limited(Mutex<HashMap<Identifier, Said>>);

/// What a place in the program has said.
struct Said {
    since: Instant,
    lines: u32,
}

/// What to do with one more line.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    Write,
    /// Say that there will be no more for a while.
    LeaveOut,
    /// The same, which was said.
    Nothing,
}

impl Said {
    fn next(&mut self, now: Instant) -> Next {
        if now.saturating_duration_since(self.since) >= PERIOD {
            (self.since, self.lines) = (now, 0);
        }
        self.lines = self.lines.saturating_add(1);
        match self.lines {
            0..=MOST_LINES => Next::Write,
            n if n == MOST_LINES + 1 => Next::LeaveOut,
            _ => Next::Nothing,
        }
    }
}

impl<S: Subscriber> Layer<S> for Limited {
    fn event_enabled(&self, event: &Event<'_>, _: Context<'_, S>) -> bool {
        let metadata = event.metadata();
        // Whoever wants to know more than usual wants all of it, and the record of changes
        // has its own rules.
        if *metadata.level() > Level::INFO || metadata.target() == netanvil_serve::AUDIT_TARGET {
            return true;
        }
        let now = Instant::now();
        let next = {
            let mut said = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let new = || Said {
                since: now,
                lines: 0,
            };
            said.entry(metadata.callsite())
                .or_insert_with(new)
                .next(now)
        };
        if next == Next::LeaveOut {
            stderr::get().say(true, leaves_out(metadata).as_bytes());
        }
        next == Next::Write
    }
}

/// A line of its own. While it handles another one, the log cannot get this one.
fn leaves_out(about: &tracing::Metadata<'_>) -> String {
    let mut time = String::new();
    let _ = SystemTime.format_time(&mut format::Writer::new(&mut time));
    let (level, target) = (about.level(), about.target());
    let line = about.line().unwrap_or(0);
    format!(
        "{time} {level:>5} {target}: more than {MOST_LINES} lines like the last ones within {} \
         seconds: the others of this time are left out (line {line})\n",
        PERIOD.as_secs()
    )
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    #[test]
    fn a_long_line_is_cut() {
        for text in ["x", "\u{fc}", "\u{1f600}"] {
            let line = text.repeat(1 << 20) + "\n";
            let short = shortened(line.as_bytes()).unwrap();
            assert!(short.len() < LONGEST_LINE + 40);
            let short = std::str::from_utf8(&short).unwrap();
            assert!(short.ends_with(" more bytes)\n"));
        }
        for length in [1, LONGEST_LINE] {
            assert_eq!(shortened(&vec![b'x'; length]), None);
        }
    }

    #[test]
    fn the_same_place_says_only_so_much() {
        let start = Instant::now();
        let mut said = Said {
            since: start,
            lines: 0,
        };
        for later in [Duration::ZERO, PERIOD] {
            let mut next = |more| said.next(start + later + more);
            for _ in 0..MOST_LINES {
                assert_eq!(next(Duration::ZERO), Next::Write);
            }
            let end = PERIOD - Duration::from_millis(1);
            assert_eq!(next(end), Next::LeaveOut);
            assert_eq!(next(end), Next::Nothing);
        }
    }

    #[test]
    fn changes_and_details_are_never_left_out() {
        #[derive(Clone, Default)]
        struct Written(std::sync::Arc<Mutex<Vec<u8>>>);
        impl Write for Written {
            fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(text);
                Ok(text.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let written = Written::default();
        let writer = written.clone();
        let log = tracing_subscriber::fmt()
            .with_max_level(Level::DEBUG)
            .with_writer(move || writer.clone())
            .finish()
            .with(Limited::default());
        tracing::subscriber::with_default(log, || {
            for _ in 0..MOST_LINES + 100 {
                tracing::warn!("refused");
                tracing::debug!("detail");
                tracing::info!(target: netanvil_serve::AUDIT_TARGET, "change");
            }
            tracing::warn!("another");
        });
        let written = String::from_utf8(written.0.lock().unwrap().clone()).unwrap();
        for (what, expected) in [
            ("refused", 1000),
            ("detail", 1100),
            ("change", 1100),
            ("another", 1),
        ] {
            assert_eq!(written.matches(what).count(), expected, "{what}");
        }
    }
}
