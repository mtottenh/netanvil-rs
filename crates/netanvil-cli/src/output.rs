//! What the commands `test` and `leader` leave behind: a report or a JSON
//! document on stdout, and an exit code. Nothing else goes to stdout.

use std::fmt::Write as _;
use std::io::{IsTerminal, Write as _};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use netanvil_proto::result::NoResult;
use netanvil_proto::ResultDocument;
use netanvil_types::text::printable;
use netanvil_types::Verdict;
use serde::Serialize;

use crate::report::Report;
use crate::stderr;

/// A table in which each column is as wide as it has to be.
pub fn columns(lines: &[Vec<String>]) -> String {
    let mut table = String::new();
    for line in lines {
        for (column, text) in line.iter().enumerate() {
            let width = lines.iter().map(|line| line[column].len()).max();
            table += &format!("  {text:<0$}", width.unwrap_or_default());
        }
        table.truncate(table.trim_end().len());
        table.push('\n');
    }
    table
}

/// The arguments or the configuration are wrong. The same as clap's.
pub const USAGE: u8 = 2;
/// The test was completed, but did not meet all criteria.
const NOT_PASSED: u8 = 3;

/// Why a command does not succeed, and its exit code. The codes are documented
/// in netanvil-cli(1), and scripts depend on them.
pub struct Failure {
    pub error: anyhow::Error,
    pub code: u8,
    /// A document with the error was written to stdout already.
    pub reported: bool,
}

impl Failure {
    pub fn usage(error: impl Into<anyhow::Error>) -> Self {
        Self {
            code: USAGE,
            ..error.into().into()
        }
    }
}

/// Anything but the arguments: the test could not be started or completed.
impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            code: 1,
            reported: false,
        }
    }
}

#[derive(clap::Args)]
pub struct OutputArgs {
    /// Output format: "text" (human-readable) or "json" (machine-readable).
    /// Both go to stdout, everything else to stderr
    #[arg(id = "output", long, default_value = "text", value_parser = OutputFormat::parse)]
    pub format: OutputFormat,
}

/// Output format for test results.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OutputFormat {
    /// Human-readable table (default)
    Text,
    /// One JSON document
    Json,
}

impl OutputFormat {
    fn parse(s: &str) -> Result<Self, String> {
        match s.to_lowercase().as_str() {
            "text" | "table" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            _ => Err("use text or json".into()),
        }
    }

    /// The format that arguments ask for, even if others of them are wrong.
    pub fn of(arguments: &[std::ffi::OsString]) -> Self {
        let mut format = Self::Text;
        let mut arguments = arguments.iter().map(|a| a.to_string_lossy());
        while let Some(argument) = arguments.next() {
            let value = match argument.strip_prefix("--output") {
                Some("") => arguments.next(),
                Some(value) => value.strip_prefix('=').map(|v| v.to_owned().into()),
                None => None,
            };
            if let Some(Ok(given)) = value.map(|v| Self::parse(&v)) {
                format = given;
            }
        }
        format
    }

    /// Print what is left to print if there is no result. The error itself has
    /// to go to stderr.
    pub fn failure(self, error: &str) {
        if self == Self::Json {
            // Nothing more can be done if this fails as well.
            let _ = print_json(&NoResult::new(error));
        }
    }
}

/// Print the result of a test and turn it into an exit code. `error` says why it
/// is not the result of the whole test.
pub fn finish(
    mut document: ResultDocument,
    error: Option<anyhow::Error>,
    format: OutputFormat,
) -> Result<ExitCode, Failure> {
    // The error of the command says more than that of the test.
    document.error = error.as_ref().map(|error| format!("{error:#}"));
    match format {
        OutputFormat::Text => {
            let mut text = Report(&document).to_string();
            judge(&mut text, verdict(&document)?, error.as_ref())
                .context("cannot format the result")?;
            print(&text)?;
        }
        OutputFormat::Json => print_json(&document)?,
    }
    if let Some(error) = error {
        return Err(Failure {
            reported: true,
            ..error.into()
        });
    }
    let verdict = verdict(&document)?;
    if !verdict.passed {
        for failure in verdict.not_met() {
            note(format_args!("Not met: {failure}\n"));
        }
        return Ok(NOT_PASSED.into());
    }
    Ok(ExitCode::SUCCESS)
}

fn verdict(document: &ResultDocument) -> anyhow::Result<&Verdict> {
    document
        .verdict
        .as_ref()
        .context("the result was not judged")
}

fn judge(out: &mut String, verdict: &Verdict, error: Option<&anyhow::Error>) -> std::fmt::Result {
    writeln!(out)?;
    writeln!(out, "{}", if verdict.passed { "PASSED" } else { "FAILED" })?;
    for criterion in &verdict.criteria {
        let state = if criterion.met { "met    " } else { "not met" };
        writeln!(out, "  {state}  {criterion}")?;
    }
    for note in &verdict.notes {
        writeln!(out, "  Note: {note}")?;
    }
    if let Some(error) = error {
        let error = format!("{error:#}");
        writeln!(out, "  Not the complete result: {}", printable(&error))?;
    }
    Ok(())
}

fn print_json(document: &impl Serialize) -> anyhow::Result<()> {
    let json = serde_json::to_string_pretty(document).context("cannot serialize the result")?;
    print(&format!("{json}\n"))
}

/// Unlike `print!`, this does not panic if nobody reads it.
pub fn print(text: &str) -> anyhow::Result<()> {
    if stderr::is_stdout() {
        // What was said before belongs above it.
        stderr::get().flush();
    }
    if std::io::stdout().is_terminal() {
        // A view would take it along when it goes.
        stderr::get().wait_for_terminal();
    }
    let mut stdout = std::io::stdout().lock();
    let written = stdout.write_all(text.as_bytes());
    written
        .and_then(|()| stdout.flush())
        .context("cannot write the result to stdout")
}

/// Print to stderr. Unlike `eprint!`, this does not panic if stderr is closed or
/// full: that must not cost anybody the result. After a signal, it does not wait.
pub fn note(text: std::fmt::Arguments) {
    stderr::get().write(text.to_string().as_bytes());
}

/// Nothing but the progress goes to the log from here.
#[cfg(test)]
pub const MODULE: &str = module_path!();

/// Shows on stderr how a test is going: in one line on a terminal, and otherwise
/// in the log.
pub struct Progress {
    is_terminal: bool,
    last_logged: Duration,
}

impl Progress {
    pub fn new() -> Self {
        Self {
            is_terminal: std::io::stderr().is_terminal(),
            last_logged: Duration::ZERO,
        }
    }

    pub fn show(&mut self, elapsed: Duration, line: impl std::fmt::Display) {
        const LOG_INTERVAL: Duration = Duration::from_secs(1);
        if self.is_terminal {
            // The next one is better than one that comes too late.
            if !stderr::get().is_behind() {
                note(format_args!("\r{line}"));
            }
        } else if elapsed.saturating_sub(self.last_logged) >= LOG_INTERVAL {
            self.last_logged = elapsed;
            tracing::info!("{}", line.to_string().trim());
        }
    }

    /// Leave the line on a terminal.
    pub fn end(&self) {
        if self.is_terminal {
            note(format_args!("\n"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_format_is_known_even_if_other_arguments_are_wrong() {
        for (arguments, expected) in [
            ("test --ouput json", OutputFormat::Text),
            ("test --output json --what", OutputFormat::Json),
            ("leader --output=JSON", OutputFormat::Json),
            ("test --output", OutputFormat::Text),
            ("test --output text", OutputFormat::Text),
            ("test --output=xml", OutputFormat::Text),
            ("test --output-dir json", OutputFormat::Text),
        ] {
            let arguments: Vec<_> = arguments.split(' ').map(Into::into).collect();
            assert_eq!(OutputFormat::of(&arguments), expected, "{arguments:?}");
        }
    }
}
