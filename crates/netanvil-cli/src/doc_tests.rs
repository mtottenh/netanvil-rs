//! Keeps the documentation in line with the program: README.md, docs/ without
//! its archive, the READMEs in [`READMES`] and the manual pages in man/.
//!
//! - Every example command goes through the parser of its program and through
//!   what that program checks before it does anything on the network.
//! - Every request to a service has a certificate that is good for it.
//! - Every option of a command is in its manual page, and every option in a
//!   manual page exists. The default that a page gives for an option is that of
//!   the program, and so are the limits that are given in prose.
//! - The tables say who may do what like the program does.
//! - A block that names a file after its language, as in
//!   ```` ```lua examples/x.lua ````, is that file, or a part of it if the name
//!   is followed by `part`.
//! - JSON examples are read with the types that the program reads them with, and
//!   named endpoints of the APIs exist.
//!
//! Links are checked by `tests/doc_links.rs`.
//!
//! How examples are found: all lines of `sh`, `bash`, `shell` and `console`
//! blocks in Markdown (and of blocks without a language that run a program), and
//! tab-indented commands in manual pages. A JSON example has to say what it is:
//! a ```` ```json TestConfig ```` block, or a comment `; json: TestConfig` before an
//! indented block in a manual page. Anything else in Markdown that looks like
//! code and mentions `netanvil-` or `curl` has to be in [`NOT_COMMANDS`].

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{CommandFactory, FromArgMatches};
use netanvil_agent::{MAX_PLUGIN_CALL_TIMEOUT, MAX_PLUGIN_LOAD_TIMEOUT};
use netanvil_certs::testing::Machine;
use netanvil_certs::{files, Files, Lifetime, Places, Request};
use netanvil_core::controller::autotune::{MAX_EXTENSION, MIN_DELAYS, MIN_INTERVALS, MIN_LIMIT};
use netanvil_core::controller::{STALL_PATIENCE, WRONG_WAY_PATIENCE};
use netanvil_core::engine::SETUP_TIMEOUT;
use netanvil_distributed::client::{MAX_ANSWER_BYTES, REACHED_WITHIN};
use netanvil_distributed::coordinator::{ANSWER_TIMEOUT, FINISH_MARGIN, STOP_NOW_TIMEOUT};
use netanvil_distributed::{TestInfo, TestQueue, LOOK_AGAIN};
use netanvil_login::{roles, Entrance, Issuer};
use netanvil_proto::cluster::{
    lease_for, MAX_CA_NAME_BYTES, MAX_HEARTBEAT, MAX_LEADERS, MAX_WORD_BYTES,
};
use netanvil_proto::AGENT_START_TIMEOUT;
use netanvil_serve::{
    Audit, Connector, HealthPort, Kind, Name, Permission, Port, Route, Service, LOGIN_PATH,
    MAX_BODY_BYTES, MAX_COMMAND_BYTES, MAX_ERROR_BYTES, MAX_VALUES,
};
use netanvil_types::criteria::Counted;
use netanvil_types::{
    InFlightCap, PluginLimits, PluginType, Protocol, RateChangeLimitsConfig, RateConfig,
    SignalName, SubmissionPolicy, TestConfig, CONTROL_INTERVALS, MAX_CONSTRAINTS, MAX_CRITERIA,
    MAX_DURATION, MAX_HEADERS, MAX_HEADER_VALUE_BYTES, MAX_SIGNALS, POLICY_TICK, SIGNAL_LIFETIME,
};

use super::{Cli, Commands};
use crate::access::Certificates;
use crate::commands::{self, certs};
use crate::rate_args::RateMode;

/// Examples that are expected to fail: those that are wrong on purpose, for
/// instance to show an error, and those that are ahead of the program. Each has
/// the file, a part of the command, a part of the message that it has to fail
/// with, and why it is in the documentation. An entry whose example works makes
/// the test fail, so that the list does not outlive its reasons.
const EXPECTED_TO_FAIL: &[(&str, &str, &str, &str)] = &[];

/// Lines of code that mention `netanvil-` or `curl` without being a command: the
/// file, a part of the line, and what it is.
const NOT_COMMANDS: &[(&str, &str, &str)] = &[(
    "docs/architecture.md",
    "netanvil-",
    "the list of crates and what they are",
)];

/// Checked besides docs/.
const READMES: &[&str] = &[
    "README.md",
    "man/README.md",
    "crates/netanvil-plugin/examples/scripts/README.md",
    "examples/wasm-plugin/README.md",
];

/// Documents that have to show files of the repository.
const SHOWS_FILES: &str = "docs/plugins.md";

/// What `[...]` in an example stands for.
const ELLIPSIS: &[&str] = &["--url", "http://target:8080/"];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Files directly in a directory of the repository that have an extension.
fn files_in(dir: &str, extension: &str) -> Vec<String> {
    let entries = std::fs::read_dir(root().join(dir)).unwrap();
    let mut files: Vec<_> = entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == extension))
        .map(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            format!("{dir}/{name}")
        })
        .collect();
    files.sort();
    files
}

/// Markdown files in a directory and below, without archives.
fn markdown_in(dir: &str, files: &mut Vec<String>) {
    files.extend(files_in(dir, "md"));
    for entry in std::fs::read_dir(root().join(dir)).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if path.is_dir() && name != "archive" {
            markdown_in(&format!("{dir}/{name}"), files);
        }
    }
}

fn markdown() -> Vec<String> {
    let mut files: Vec<_> = READMES.iter().map(|f| f.to_string()).collect();
    markdown_in("docs", &mut files);
    files
}

fn manual_pages() -> Vec<String> {
    files_in("man", "scd")
}

fn read(file: &str) -> String {
    std::fs::read_to_string(root().join(file)).unwrap_or_else(|e| panic!("{file}: {e}"))
}

/// What scdoc makes of the escapes in a line.
fn unescape(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next().unwrap_or('\\')),
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Finding the examples
// ---------------------------------------------------------------------------

struct Example {
    file: String,
    line: usize,
    text: String,
}

struct Block {
    line: usize,
    /// The first word after the fence.
    language: String,
    /// The second one.
    kind: String,
    /// The third one.
    extent: String,
    lines: Vec<String>,
}

/// The backticks or tildes that open or close a block.
fn fence(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let mark = line.chars().next().filter(|c| "`~".contains(*c))?;
    let length = line.len() - line.trim_start_matches(mark).len();
    (length >= 3).then(|| &line[..length])
}

/// The fenced blocks, and the lines of indented ones with their numbers.
fn code_blocks(text: &str) -> (Vec<Block>, Vec<(usize, &str)>) {
    let mut blocks = Vec::new();
    let mut indented = Vec::new();
    let mut open: Option<(&str, Block)> = None;
    // Indented code starts after an empty line.
    let mut may_be_indented = true;
    for (i, line) in text.lines().enumerate() {
        match &mut open {
            Some((opening, _)) if fence(line).is_some_and(|f| f.starts_with(*opening)) => {
                blocks.extend(open.take().map(|(_, block)| block));
            }
            Some((_, block)) => block.lines.push(line.to_string()),
            None => {
                let is_indented = line.starts_with("    ") || line.starts_with('\t');
                may_be_indented = if let Some(opening) = fence(line) {
                    let mut info = line.trim_start()[opening.len()..].split_whitespace();
                    let block = Block {
                        line: i + 2,
                        language: info.next().unwrap_or_default().to_string(),
                        kind: info.next().unwrap_or_default().to_string(),
                        extent: info.next().unwrap_or_default().to_string(),
                        lines: Vec::new(),
                    };
                    open = Some((opening, block));
                    false
                } else if is_indented && may_be_indented {
                    indented.push((i + 1, line));
                    true
                } else {
                    line.trim().is_empty()
                };
            }
        }
    }
    blocks.extend(open.map(|(_, block)| block));
    (blocks, indented)
}

/// The file that a block says it shows.
fn shown_file(block: &Block) -> Option<&str> {
    (block.kind.contains('/')).then_some(&block.kind)
}

/// Whether a line begins like a command.
fn runs_a_program(line: &str) -> bool {
    let line = line.trim_start().trim_start_matches(['(', '$', ' ']);
    let is_setting = |w: &&str| {
        w.split_once('=')
            .is_some_and(|(name, _)| name.chars().all(|c| c.is_ascii_uppercase() || c == '_'))
    };
    let first = line.split_whitespace().find(|w| !is_setting(w));
    let first = first.unwrap_or_default().trim_start_matches("./");
    first.starts_with("netanvil")
        || first.starts_with("scripts/")
        || [
            "curl", "cargo", "openssl", "rustup", "umask", "ln", "cd", "make", "sudo",
        ]
        .contains(&first)
}

fn is_shell(block: &Block) -> bool {
    match block.language.as_str() {
        "sh" | "bash" | "shell" | "console" => true,
        "" => block.lines.iter().any(|line| runs_a_program(line)),
        _ => false,
    }
}

/// JSON, also if the block does not say so.
fn is_json(block: &Block) -> bool {
    match block.language.as_str() {
        "json" | "jsonc" => true,
        "" => {
            let first = block.lines.iter().map(|l| l.trim()).find(|l| !l.is_empty());
            first.is_some_and(|l| l.starts_with('{') || l.starts_with("[{"))
        }
        _ => false,
    }
}

/// Joins continued lines, and lines that are inside of quotes.
fn commands(file: &str, lines: impl IntoIterator<Item = (usize, String)>) -> Vec<Example> {
    let mut examples: Vec<Example> = Vec::new();
    let mut pending: Option<Example> = None;
    for (line, text) in lines {
        let mut example = match pending.take() {
            Some(mut example) => {
                example.text.push_str(&text);
                example
            }
            None => Example {
                file: file.into(),
                line,
                text: text.trim_start().trim_start_matches("$ ").into(),
            },
        };
        if example.text.starts_with('#') || example.text.is_empty() {
            continue;
        }
        if let Some(start) = example.text.strip_suffix('\\') {
            example.text = start.into();
            pending = Some(example);
        } else if matches!(lex(&example.text), Err(LexError::Open)) {
            example.text.push('\n');
            pending = Some(example);
        } else {
            examples.push(example);
        }
    }
    examples.extend(pending);
    examples
}

fn markdown_examples(file: &str) -> Vec<Example> {
    let mut examples = Vec::new();
    for block in code_blocks(&read(file)).0 {
        if is_shell(&block) {
            let lines = (block.line..).zip(block.lines);
            examples.extend(commands(file, lines));
        }
    }
    examples
}

/// A tab-indented block of a manual page.
struct Indented {
    section: String,
    /// The comment before the block.
    comment: String,
    /// Each with its line number.
    lines: Vec<(usize, String)>,
    /// Between ```` ``` ````. Otherwise scdoc joins the lines to one paragraph.
    is_literal: bool,
}

fn indented_blocks(text: &str) -> Vec<Indented> {
    let mut blocks: Vec<Indented> = Vec::new();
    let (mut section, mut comment, mut inside) = (String::new(), String::new(), false);
    for (i, line) in text.lines().enumerate() {
        if let Some(indented) = line.strip_prefix('\t') {
            if !inside {
                blocks.push(Indented {
                    section: section.clone(),
                    comment: std::mem::take(&mut comment),
                    lines: Vec::new(),
                    is_literal: false,
                });
                inside = true;
            }
            let block = blocks.last_mut().unwrap();
            if indented.trim_start() == "```" {
                block.is_literal = true;
            } else {
                block.lines.push((i + 1, unescape(indented)));
            }
            continue;
        }
        inside = false;
        if let Some(name) = line.strip_prefix("# ") {
            section = name.to_string();
        }
        if let Some(text) = line.strip_prefix(';') {
            comment = text.trim().to_string();
        } else if !line.is_empty() {
            comment.clear();
        }
    }
    blocks
}

fn manual_examples(file: &str) -> Vec<Example> {
    let mut examples = Vec::new();
    let text = read(file);
    assert!(
        !text.lines().any(|line| line.starts_with("```")),
        "{file}: indent examples with a tab, literal blocks are not checked"
    );
    for Indented {
        section,
        comment,
        lines,
        is_literal,
    } in indented_blocks(&text)
    {
        if comment.starts_with("json:") {
            continue;
        }
        assert!(
            section != "EXAMPLES" || lines.len() == 1 || is_literal,
            "{file}:{}: put these lines between ``` so that they stay separate",
            lines[0].0
        );
        // Elsewhere, indented text is mostly the description of an option.
        let lines = lines
            .into_iter()
            .filter(|(_, line)| section == "EXAMPLES" || runs_a_program(line));
        examples.extend(commands(file, lines));
    }
    examples
}

fn examples() -> Vec<Example> {
    let mut examples: Vec<_> = markdown()
        .iter()
        .flat_map(|f| markdown_examples(f))
        .collect();
    examples.extend(manual_pages().iter().flat_map(|f| manual_examples(f)));
    examples
}

// ---------------------------------------------------------------------------
// Reading a command line like a shell
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum LexError {
    /// A quote or `$(` is not closed.
    Open,
    Unknown(String),
}

/// Splits a line into the commands on it, each with its words. What is in `$(..)`
/// becomes a command of its own, and the word gets a stand-in for its output.
fn lex(line: &str) -> Result<Vec<Vec<String>>, LexError> {
    let unknown = |what: &str| Err(LexError::Unknown(what.into()));
    let mut commands = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word: Option<String> = None;
    let mut is_quoted = false;
    let mut quote = None;
    // Whether the next word is the file of a redirection.
    let mut redirected = false;
    let mut chars = line.chars().peekable();
    loop {
        let c = chars.next();
        match (quote, c) {
            (Some(q), Some(c)) if c == q => quote = None,
            (Some(_), None) => return Err(LexError::Open),
            (Some('\''), Some(c)) => word.get_or_insert_default().push(c),
            (_, Some('$')) if chars.peek() == Some(&'(') => {
                chars.next();
                let mut depth = 1;
                let mut inner = String::new();
                loop {
                    let c = chars.next().ok_or(LexError::Open)?;
                    depth += i32::from(c == '(') - i32::from(c == ')');
                    if depth == 0 {
                        break;
                    }
                    inner.push(c);
                }
                let output = match inner.split_whitespace().collect::<Vec<_>>()[..] {
                    ["cat", _file] => "0123456789abcdef0123456789abcdef",
                    ["command", "-v", program] if program.starts_with("netanvil") => program,
                    _ => return unknown(&format!("the test does not know $({inner})")),
                };
                word.get_or_insert_default().push_str(output);
            }
            (_, Some('$')) => return unknown("a variable, whose value the test does not know"),
            (Some('"'), Some('\\')) => {
                let next = chars.next().ok_or(LexError::Open)?;
                if !['"', '\\', '$', '`', '\n'].contains(&next) {
                    word.get_or_insert_default().push('\\');
                }
                word.get_or_insert_default().push(next);
            }
            (Some(_), Some(c)) => word.get_or_insert_default().push(c),
            (None, Some(q @ ('\'' | '"'))) => {
                quote = Some(q);
                is_quoted = true;
                word.get_or_insert_default();
            }
            (None, Some('\\')) => word.get_or_insert_default().extend(chars.next()),
            (None, Some('#')) if word.is_none() => {
                chars.by_ref().for_each(drop);
            }
            (None, Some('<')) => {
                return unknown("unquoted '<': a placeholder, or input that the test does not know")
            }
            (None, end) if end.is_none_or(|c| " \t\n|&;>()".contains(c)) => {
                // The number of a stream, as in 2>file.
                if end == Some('>') && word.as_deref().is_some_and(|w| w == "1" || w == "2") {
                    word = None;
                }
                if let Some(word) = word.take() {
                    if !std::mem::take(&mut redirected) {
                        if !is_quoted && word == "[...]" {
                            words.extend(ELLIPSIS.iter().map(|w| w.to_string()));
                        } else if !is_quoted && (word.contains('[') || word == "...") {
                            return unknown(&format!("unknown placeholder {word}"));
                        } else {
                            words.push(word);
                        }
                    }
                }
                is_quoted = false;
                match end {
                    Some('>') => {
                        redirected = true;
                        chars.next_if_eq(&'>');
                        // As in 2>&1.
                        if chars.next_if_eq(&'&').is_some() {
                            chars.next();
                            redirected = false;
                        }
                    }
                    Some('|' | '&' | ';') | None => {
                        if !words.is_empty() {
                            commands.push(std::mem::take(&mut words));
                        }
                        if end.is_none() {
                            return Ok(commands);
                        }
                    }
                    _ => {}
                }
            }
            (None, Some(c)) => word.get_or_insert_default().push(c),
            (None, None) => unreachable!("handled with the separators"),
        }
    }
}

// ---------------------------------------------------------------------------
// Checking a command
// ---------------------------------------------------------------------------

#[path = "../tests/logins/mod.rs"]
mod logins;

/// Files that stand in for those of the examples.
struct Fixtures {
    dir: tempfile::TempDir,
    /// For the users of the daemon that has the same directory.
    logins: logins::Logins,
    /// Has certificates of all kinds.
    machine: Machine,
}

impl Fixtures {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("text"), "text").unwrap();
        std::fs::write(dir.path().join("rate.json"), rate_config_example()).unwrap();
        Self {
            logins: logins::Logins::at(dir.path()),
            dir,
            machine: Machine::new(),
        }
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).to_str().unwrap().into()
    }

    /// What to give an option that names a file, so that it can be read. The
    /// files of the examples are those of the reader.
    fn stand_in(&self, command: &str, option: &str, value: &str) -> Option<String> {
        let kind = match (command, option) {
            ("agent", _) => Kind::Agent,
            (_, "--api-tls-cert" | "--api-tls-key") => Kind::Server,
            _ => Kind::Leader,
        };
        let certs = self.machine.dir();
        let certificate = match option {
            "--certs" => Some(certs.path().into()),
            "--login" => Some(self.logins.dir(Kind::Viewer)),
            "--tls-ca" | "--api-tls-ca" | "--target-ca" => Some(certs.trusted()),
            "--tls-cert" | "--api-tls-cert" | "--target-cert" => Some(certs.certificate(kind)),
            "--tls-key" | "--api-tls-key" | "--target-key" => Some(certs.key(kind)),
            _ => None,
        };
        if let Some(path) = certificate {
            return Some(path.to_str().unwrap().into());
        }
        let name = match option {
            "--results-dir" => return Some(self.path(".")),
            "--payload-file" | "--redis-password-file" => "text".into(),
            "--rate-config" => "rate.json".into(),
            "--artifact-dir" => "artifacts".into(),
            "--plugin" => {
                let extension = Path::new(value).extension()?.to_str()?;
                let name = format!("plugin.{extension}");
                std::fs::write(self.dir.path().join(&name), "-- plugin").unwrap();
                name
            }
            _ => return None,
        };
        Some(self.path(&name))
    }

    /// Files of an operator for a browser. It would ask for a password.
    fn check_openssl(&self, args: &[&str]) -> Result<(), String> {
        if !args.starts_with(&["pkcs12", "-export"]) {
            return Err("the test does not know this use of openssl".into());
        }
        let output = std::process::Command::new("openssl")
            .args(args)
            .args(["-passout", "pass:example"])
            .current_dir(self.machine.dir().path())
            .output();
        let output = output.map_err(|e| e.to_string())?;
        match output.status.success() {
            true => Ok(()),
            false => Err(String::from_utf8_lossy(&output.stderr).into_owned()),
        }
    }

    fn with_stand_ins(&self, words: &[String]) -> Vec<String> {
        let command = words.iter().skip(1).find(|w| !w.starts_with('-'));
        let command = command.map_or("", String::as_str);
        let mut words = words.to_vec();
        for i in 1..words.len() {
            if let Some(value) = self.stand_in(command, &words[i - 1], &words[i]) {
                words[i] = value;
            }
        }
        // Without the option, the certificates are in the directory of the reader.
        let has = |option: &str| words.iter().any(|word| word == option);
        let needs_some = ["agent", "leader", "leader-server"].contains(&command)
            || command == "test" && has("--api-port");
        let mut more: Vec<String> = Vec::new();
        if needs_some && !has("--certs") {
            let certs = self.machine.dir().path().to_str().unwrap();
            more.extend(["--certs".into(), certs.into()]);
        }
        if command == "leader-server" && !has("--results-dir") {
            more.extend(["--results-dir".into(), self.path(".")]);
        }
        if command == "watch" && !has("--login") {
            let login = self.logins.dir(Kind::Viewer);
            more.extend(["--login".into(), login.to_str().unwrap().into()]);
        }
        words.extend(more);
        words
    }
}

fn check_command(words: &[String], fixtures: &Fixtures) -> Result<(), String> {
    // Settings for one command, such as RUST_LOG=debug.
    let is_setting = |w: &&String| {
        w.split_once('=')
            .is_some_and(|(name, _)| name.chars().all(|c| c.is_ascii_uppercase() || c == '_'))
    };
    let words = match words {
        [sudo, option, _user, command @ ..] if sudo == "sudo" && option == "-u" => command,
        [sudo, command @ ..] if sudo == "sudo" => command,
        command => command,
    };
    let words = &words[words.iter().take_while(is_setting).count()..];
    let Some(program) = words.first() else {
        return Ok(());
    };
    let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    // Where it is installed does not matter.
    let name = match program.rsplit_once('/') {
        Some((_, name)) if name.starts_with("netanvil") => name,
        _ => program.trim_start_matches("./"),
    };
    match name {
        "netanvil-cli" => check_cli(&fixtures.with_stand_ins(words)),
        "netanvil-test-server"
        | "netanvil-tcp-echo"
        | "netanvil-udp-echo"
        | "netanvil-dns-echo" => match netanvil_test_servers::cli::parse(words) {
            Err(e) if e.use_stderr() => Err(e.to_string()),
            _ => Ok(()),
        },
        "curl" => check_curl(&args),
        "openssl" => fixtures.check_openssl(&args),
        "cargo" => check_cargo(&args),
        "man/build.sh" if args.is_empty() => Ok(()),
        "crates/netanvil-core/tests/control_sim/decisions.py"
            if matches!(args[..], ["record", _] | ["compare", _, _])
                && root().join(name).is_file() =>
        {
            Ok(())
        }
        "make" if args.starts_with(&["-C", "man"]) => check_make(&args[2..]),
        // Installing what builds the manual pages.
        "apt" | "brew" if args == ["install", "scdoc"] => Ok(()),
        "pacman" if args == ["-S", "scdoc"] => Ok(()),
        "man" => match args[..] {
            ["-l", page] if page.starts_with("man/generated/") => {
                let source = page.replace("generated/", "") + ".scd";
                match root().join(&source).is_file() {
                    true => Ok(()),
                    false => Err(format!("there is no {source}")),
                }
            }
            _ => Err("the test does not know this use of man".into()),
        },
        "ln" if matches!(args[..], ["-s" | "-sf", _, _]) => Ok(()),
        "cp" if args.len() == 2 => Ok(()),
        // Where a daemon looks if nobody says anything else, and for its user only.
        "install" if args == ["-d", "-o", "netanvil", "-m", "700", Places::OF_THE_DAEMON] => Ok(()),
        "cd" if args.len() == 1 => Ok(()),
        "rustup" if args.starts_with(&["target", "add"]) => Ok(()),
        "python3" if args.starts_with(&["-m", "http.server"]) => Ok(()),
        _ => Err(format!(
            "the test does not know how to check '{}'",
            words.join(" ")
        )),
    }
}

/// Targets of man/Makefile, and settings for it.
fn check_make(args: &[&str]) -> Result<(), String> {
    let makefile = read("man/Makefile");
    for target in args.iter().filter(|a| !a.contains('=')) {
        let rule = format!("{target}:");
        if !makefile.lines().any(|line| line.starts_with(&rule)) {
            return Err(format!("man/Makefile has no target {target}"));
        }
    }
    Ok(())
}

fn check_cargo(args: &[&str]) -> Result<(), String> {
    let known = ["build", "check", "clippy", "fmt", "new", "run", "test"];
    if !args.first().is_some_and(|a| known.contains(a)) {
        return Err("unknown cargo command".into());
    }
    for pair in args.windows(2) {
        if let ["-p" | "--bin", name] = pair {
            if !root().join("crates").join(name).is_dir() {
                return Err(format!("there is no crate {name}"));
            }
        }
    }
    Ok(())
}

fn check_cli(words: &[String]) -> Result<(), String> {
    let matches = match Cli::command().try_get_matches_from(words) {
        Ok(matches) => matches,
        Err(e) if e.use_stderr() => return Err(e.to_string()),
        // --help and --version
        Err(_) => return Ok(()),
    };
    let cli = Cli::from_arg_matches(&matches).map_err(|e| e.to_string())?;
    let given = matches.subcommand().ok_or("no command")?.1;
    let failed = |e: anyhow::Error| format!("{e:#}");
    match cli.command {
        Commands::Test {
            test,
            api_port,
            certs,
            cpus: _,
            output: _,
            dashboard: _,
        } => {
            let config = test.into_config(given).map_err(failed)?;
            crate::commands::test::check(config, api_port, certs).map_err(|f| failed(f.error))?;
        }
        Commands::Leader {
            workers: _,
            test,
            _cpus: _,
            output: _,
            certs,
            files,
            metrics_port,
            dashboard: _,
        } => {
            let config = test.into_config(given).map_err(failed)?;
            crate::commands::leader::check(config, certs, files, metrics_port)
                .map_err(|f| failed(f.error))?;
        }
        Commands::Agent {
            certs,
            files,
            exposure,
            listen: _,
            node_id: _,
            cores: _,
            metrics_port: _,
            cpus: _,
            isolate_cpus: _,
            allow_js_plugins: _,
            max_plugin_memory: _,
            max_plugin_load_timeout: _,
            max_plugin_call_timeout: _,
        } => {
            let certificates = Certificates::new(certs).map_err(failed)?;
            certificates.agent(files, exposure).map_err(failed)?;
        }
        Commands::LeaderServer {
            certs,
            files,
            api_files,
            exposure: _,
            listen: _,
            workers: _,
            daemon,
            max_results: _,
            audit_log: _,
            metrics_port: _,
            no_submitted_metrics_url: _,
            external_metrics_url: _,
            external_metrics_field: _,
        } => {
            let certificates = Certificates::new(certs).map_err(failed)?;
            let api_files = certificates.api(api_files).map_err(failed)?;
            certificates.leader(files).map_err(failed)?;
            daemon.check().map_err(failed)?;
            daemon
                .entrance(&api_files, Audit::default())
                .map_err(failed)?;
        }
        Commands::Watch {
            leader,
            login,
            test: _,
        } => {
            crate::commands::watch::check(&leader, login).map_err(failed)?;
        }
        Commands::Certs(args) => args.check().map_err(failed)?,
        // The parser knows all that can be wrong with the arguments alone.
        Commands::Users(_) | Commands::Login(_) | Commands::Logout(_) => {}
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// API requests
// ---------------------------------------------------------------------------

fn all_routes() -> [(Port, Vec<Route>); 3] {
    let leader = netanvil_distributed::leader_api::route_list();
    [
        (Port::Test, netanvil_api::server::route_list()),
        (Port::Agent, netanvil_agent::server::route_list()),
        (Port::LeaderServer, leader),
    ]
}

/// The services that have a route, and what it needs. A segment in braces stands
/// for anything, and so does one that the documentation leaves open with `...` or
/// `<...>`.
fn services(method: &str, path: &str) -> Vec<(Port, Permission)> {
    let routes = all_routes();
    let is_open = |s: &str| s.starts_with('{') || s.starts_with('<') || s == "...";
    let same = |route: &str| {
        let (route, path): (Vec<_>, Vec<_>) =
            (route.split('/').collect(), path.split('/').collect());
        route.len() == path.len()
            && route
                .iter()
                .zip(&path)
                .all(|(a, b)| a == b || is_open(a) || is_open(b))
    };
    routes
        .iter()
        .flat_map(|(port, routes)| routes.iter().map(move |route| (*port, route)))
        .filter(|(_, route)| route.method.as_str() == method && same(&route.path))
        .map(|(port, route)| (port, route.permission))
        .collect()
}

fn check_curl(args: &[&str]) -> Result<(), String> {
    let (mut method, mut url, mut body, mut is_json) = (None, None, None, false);
    let (mut ca, mut certificate, mut key, mut is_repeated) = (None, None, None, false);
    let mut args = args.iter();
    while let Some(&arg) = args.next() {
        let mut value = || args.next().copied().ok_or(format!("{arg} needs a value"));
        match arg {
            "-X" => method = Some(value()?),
            "-d" => body = Some(value()?),
            "-H" => {
                let header = value()?.to_ascii_lowercase();
                is_json |= header == "content-type: application/json";
            }
            "--cacert" => ca = Some(value()?),
            "--cert" => certificate = Some(value()?),
            "--key" => key = Some(value()?),
            "--connect-timeout" | "--retry" | "--retry-delay" => {
                value()?.parse::<u32>().map_err(|e| format!("{arg}: {e}"))?;
            }
            "--retry-all-errors" => is_repeated = true,
            "-s" | "-sS" | "-f" => {}
            _ if arg.starts_with("http") && url.is_none() => url = Some(arg),
            _ => return Err(format!("the test does not know the curl argument {arg}")),
        }
    }
    let url = url.ok_or("no URL")?;
    let rest = url.strip_prefix("https://");
    let (_, path) = rest.ok_or("no https")?.split_once('/').ok_or("no path")?;
    let path = format!("/{}", path.split('?').next().unwrap_or_default());
    let method = method.unwrap_or(if body.is_some() { "POST" } else { "GET" });
    if is_repeated && method != "GET" {
        return Err(format!("{method} {path} could be carried out twice"));
    }
    let mut services = services(method, &path);
    if services.is_empty() {
        return Err(format!("no API has {method} {path}"));
    }
    let (Some(_), Some(certificate), Some(key)) = (ca, certificate, key) else {
        return Err("a service needs --cacert, --cert and --key".into());
    };
    // The name of the file says what it is.
    let name = certificate.strip_suffix(".crt");
    let name = name.filter(|name| key == format!("{name}.key"));
    let name = name.ok_or("--cert and --key have to be KIND.crt and KIND.key")?;
    match name.rsplit('/').next().unwrap_or_default() {
        // From a login, which can be that of anybody.
        "client" => {
            services.retain(|(port, _)| port.has_users());
            if services.is_empty() {
                return Err(format!("no service with users has {method} {path}"));
            }
        }
        kind => {
            let kind: Kind = kind.parse()?;
            services.retain(|(port, needed)| {
                !port.has_users() && port.permissions(kind).contains(needed)
            });
            if services.is_empty() {
                return Err(format!(
                    "nobody with a certificate of kind {kind} may use {method} {path}. For a \
                     leader daemon, it is client.crt"
                ));
            }
        }
    }
    let Some(body) = body else {
        return match method {
            "PUT" => Err("a PUT request needs a body".into()),
            _ => Ok(()),
        };
    };
    if !is_json {
        return Err("a body needs -H 'Content-Type: application/json'".into());
    }
    services
        .iter()
        .try_for_each(|(port, _)| check_body(*port, &path, body))
}

fn check_body(port: Port, path: &str, body: &str) -> Result<(), String> {
    use netanvil_proto::messages::{
        PushSignalRequest, UpdateControllerRequest, UpdateMetadataRequest, UpdateRateRequest,
        UpdateTargetsRequest,
    };
    let last = path.rsplit('/').next().unwrap_or_default();
    match (port, last) {
        (Port::LeaderServer, "tests") => check_json("TestConfig", body),
        (Port::Agent, "start") => check_json("TestConfig", body),
        (_, "rate" | "hold") => {
            let request = parse::<UpdateRateRequest>(body)?;
            request.checked().map(drop).map_err(|e| e.to_string())
        }
        (_, "signal") => parse::<PushSignalRequest>(body).map(drop),
        (_, "targets") => parse::<UpdateTargetsRequest>(body).map(drop),
        (_, "headers") => parse::<UpdateMetadataRequest>(body).map(drop),
        (_, "controller") => parse::<UpdateControllerRequest>(body).map(drop),
        _ => Err(format!("the test does not know the body of {path}")),
    }
}

fn parse<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, String> {
    serde_json::from_str(json).map_err(|e| format!("invalid JSON: {e}"))
}

/// Read and check a JSON example as the program does.
fn check_json(kind: &str, json: &str) -> Result<(), String> {
    let text = |e: &dyn std::fmt::Display| e.to_string();
    match kind {
        "TestConfig" => {
            let config = parse::<TestConfig>(json)?;
            config.validate().map_err(|e| text(&e))?;
            let policy = SubmissionPolicy::for_leader(None, true);
            policy.check(&config).map_err(|e| text(&e))
        }
        // One for older releases. It has to be read as such.
        "OldTestConfig" => {
            let old = parse(json)?;
            let config = netanvil_types::old_format::read_test(&old).map_err(|e| text(&e))?;
            config.validate().map_err(|e| text(&e))?;
            let explanation = netanvil_types::old_format::explain_test(&old);
            explanation.map(drop).ok_or("it is not an old test".into())
        }
        "RateConfig" => parse::<RateConfig>(json)?.validate().map_err(|e| text(&e)),
        _ => Err(format!(
            "the test does not know the JSON type '{kind}' (TestConfig, OldTestConfig or \
             RateConfig)"
        )),
    }
}

/// File, line, type and text of every JSON example.
fn json_examples() -> Vec<(String, usize, String, String)> {
    let mut examples = Vec::new();
    for file in markdown() {
        for block in code_blocks(&read(&file)).0 {
            if is_json(&block) {
                // jsonc has comments.
                let is_comment = |l: &&String| l.trim_start().starts_with("//");
                let lines: Vec<_> = block.lines.iter().filter(|l| !is_comment(l)).collect();
                let text: Vec<_> = lines.into_iter().map(String::as_str).collect();
                examples.push((file.clone(), block.line, block.kind, text.join("\n")));
            }
        }
    }
    for file in manual_pages() {
        for Indented { comment, lines, .. } in indented_blocks(&read(&file)) {
            let kind = comment.strip_prefix("json:").map(str::trim);
            let is_json = lines[0].1.trim_start().starts_with(['{', '[']);
            if kind.is_some() || is_json {
                let line = lines[0].0;
                let text: Vec<_> = lines.into_iter().map(|(_, text)| text).collect();
                let kind = kind.unwrap_or_default().to_string();
                examples.push((file.clone(), line, kind, text.join("\n")));
            }
        }
    }
    examples
}

/// What `--rate-config` gets in the examples: the one that the manual shows.
fn rate_config_example() -> String {
    let example = json_examples()
        .into_iter()
        .find(|(_, _, kind, _)| kind == "RateConfig");
    example.expect("no RateConfig example").3
}

fn report(what: &str, failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{} {what}:\n\n{}\n",
        failures.len(),
        failures.join("\n\n")
    );
}

// ---------------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------------

/// A README next to plugin scripts runs those.
fn check_scripts_exist(file: &str, command: &str) -> Result<(), String> {
    let Some(dir) = file.strip_suffix("/scripts/README.md") else {
        return Ok(());
    };
    let dir = root().join(dir).join("scripts");
    let words: Vec<_> = command.split_whitespace().collect();
    for pair in words.windows(2) {
        if pair[0] == "--plugin" && !pair[1].ends_with(".wasm") && !dir.join(pair[1]).is_file() {
            return Err(format!("there is no script {}", pair[1]));
        }
    }
    Ok(())
}

#[test]
fn code_that_is_not_checked_is_no_command() {
    let mut failures = Vec::new();
    let mut used = BTreeSet::new();
    for file in markdown() {
        let text = read(&file);
        let (blocks, indented) = code_blocks(&text);
        let unchecked = blocks
            .iter()
            // Blocks that show a file are compared with it instead.
            .filter(|block| !is_shell(block) && !is_json(block) && shown_file(block).is_none())
            .flat_map(|block| (block.line..).zip(block.lines.iter().map(String::as_str)));
        for (number, line) in unchecked.chain(indented) {
            if !line.contains("netanvil-") && !line.contains("curl") {
                continue;
            }
            let known = NOT_COMMANDS
                .iter()
                .position(|(f, part, _)| *f == file && line.contains(part));
            match known {
                Some(i) => drop(used.insert(i)),
                None => failures.push(format!(
                    "{file}:{number}: {}\n    put commands into a ```sh block, or list the line \
                     in NOT_COMMANDS",
                    line.trim()
                )),
            }
        }
    }
    assert_eq!(
        used.len(),
        NOT_COMMANDS.len(),
        "an entry of NOT_COMMANDS matches no line"
    );
    report("lines look like commands that are not checked", failures);
}

#[test]
fn shown_files_are_the_files() {
    let mut failures = Vec::new();
    for file in markdown() {
        let mut shown = 0;
        for block in code_blocks(&read(&file)).0 {
            let Some(path) = shown_file(&block) else {
                continue;
            };
            shown += 1;
            let text: String = block.lines.iter().map(|l| format!("{l}\n")).collect();
            let content = read(path);
            let is_same = match block.extent.as_str() {
                "" => text == content,
                "part" => content.contains(&text),
                other => panic!("{file}:{}: unknown word {other}", block.line),
            };
            if !is_same {
                failures.push(format!(
                    "{file}:{}: the block differs from {path}",
                    block.line
                ));
            }
        }
        // A change of format must not let all blocks pass unseen.
        assert!(file != SHOWS_FILES || shown > 0, "{file}: no file is shown");
    }
    report("blocks are out of date", failures);
}

/// Every block of the plugin documentation that is in TOML or Rust is a file
/// or a part of one, unless it says that it is a fragment.
#[test]
fn plugin_code_is_not_kept_by_hand() {
    let by_hand: Vec<_> = code_blocks(&read(SHOWS_FILES))
        .0
        .iter()
        .filter(|block| ["rust", "toml"].contains(&block.language.as_str()))
        .filter(|block| shown_file(block).is_none() && block.kind != "fragment")
        .map(|block| format!("{SHOWS_FILES}:{}: name the file it shows", block.line))
        .collect();
    report("blocks are not compared with a file", by_hand);
}

#[test]
fn example_commands_work() {
    let fixtures = Fixtures::new();
    let examples = examples();
    // A change of format must not let all examples pass unseen.
    let mut expected = manual_pages();
    expected.push("README.md".into());
    for file in expected {
        assert!(
            examples.iter().any(|e| e.file == file),
            "{file}: no example found"
        );
    }

    let mut failures = Vec::new();
    let mut used = BTreeSet::new();
    for Example { file, line, text } in &examples {
        let result = match lex(text) {
            Ok(commands) => commands
                .iter()
                .try_for_each(|words| check_command(words, &fixtures)),
            Err(LexError::Open) => Err("a quote or $( is not closed".into()),
            Err(LexError::Unknown(what)) => Err(what),
        };
        let result = result.and_then(|()| check_scripts_exist(file, text));
        let wrong = EXPECTED_TO_FAIL
            .iter()
            .position(|(f, part, ..)| f == file && text.contains(part));
        let problem = match (result, wrong) {
            (Ok(()), None) => continue,
            (Err(message), None) => message,
            (result, Some(i)) => {
                used.insert(i);
                let (_, _, expected, reason) = EXPECTED_TO_FAIL[i];
                match result {
                    Err(message) if message.contains(expected) => continue,
                    other => format!("has to fail with '{expected}' ({reason}), got {other:?}"),
                }
            }
        };
        let problem = problem.trim().replace('\n', "\n    ");
        failures.push(format!("{file}:{line}: {text}\n    {problem}"));
    }
    assert_eq!(
        used.len(),
        EXPECTED_TO_FAIL.len(),
        "an entry of EXPECTED_TO_FAIL matches no example"
    );
    report("examples do not work", failures);
}

/// `scdoc` makes no page if a line of text begins like a heading, which can happen when a
/// paragraph gets other line breaks.
#[test]
fn only_headings_of_manual_pages_begin_with_a_hash() {
    let mut failures = Vec::new();
    for file in manual_pages() {
        for (i, line) in read(&file).lines().enumerate() {
            let text = line.trim_start_matches('#');
            if text != line && !text.starts_with(' ') {
                failures.push(format!("{file}:{}: {line}", i + 1));
            }
        }
    }
    report("lines of text begin like a heading", failures);
}

#[test]
fn json_examples_are_valid() {
    let examples = json_examples();
    assert!(!examples.is_empty());
    let failures = examples.iter().filter_map(|(file, line, kind, text)| {
        let error = check_json(kind, text).err()?;
        Some(format!("{file}:{line}: JSON example\n    {error}"))
    });
    report("JSON examples are wrong", failures.collect());
}

#[test]
fn endpoints_in_the_documentation_exist() {
    let mut failures = Vec::new();
    let mut found = 0;
    for file in markdown().into_iter().chain(manual_pages()) {
        // Code blocks show requests to targets, and curl commands are checked
        // as examples.
        let mut in_code = false;
        for (i, line) in read(&file).lines().enumerate() {
            in_code ^= fence(line).is_some();
            if in_code {
                continue;
            }
            let line = unescape(line);
            let words: Vec<_> = line
                .split(|c: char| c.is_whitespace() || "`*|()".contains(c))
                .filter(|w| !w.is_empty())
                .collect();
            for pair in words.windows(2) {
                let (mut method, mut path) = (pair[0], pair[1]);
                // In tables, the path comes first.
                if path.starts_with(['G', 'P', 'D']) && method.starts_with('/') {
                    std::mem::swap(&mut method, &mut path);
                }
                let method = method.trim_start_matches('_');
                if !["GET", "PUT", "POST", "DELETE"].contains(&method) || !path.starts_with('/') {
                    continue;
                }
                let path = match path.ends_with("...") {
                    true => path,
                    false => path.trim_end_matches([',', '.', ':', ';', '_']),
                };
                found += 1;
                let is_login = (method, path) == ("POST", LOGIN_PATH);
                if !is_login && services(method, path).is_empty() {
                    failures.push(format!("{file}:{}: no API has {method} {path}", i + 1));
                }
            }
        }
    }
    assert!(found > 0);
    report("endpoints do not exist", failures);
}

/// The counterpart of the test above.
#[test]
fn manual_pages_name_all_endpoints() {
    let mut failures = Vec::new();
    for (port, routes) in all_routes() {
        let (own, also) = match port {
            Port::Test => ("netanvil-cli-test", None),
            // It says that the agent has all of these.
            Port::Agent => ("netanvil-cli-agent", Some("netanvil-cli-test")),
            Port::LeaderServer => ("netanvil-cli-leader-server", None),
        };
        let page = |name: &str| read(&format!("man/{name}.1.scd"));
        let pages: String = [own].into_iter().chain(also).map(page).collect();
        for route in routes {
            let request = format!("*{} {}*", route.method, route.path);
            if !pages.contains(&request) {
                failures.push(format!("man/{own}.1.scd: {request} is missing"));
            }
        }
    }
    report("manual pages lack endpoints", failures);
}

/// The tables under "Services and permissions", which are written by hand.
#[test]
fn everybody_can_do_what_the_documentation_says() {
    let text = read("docs/architecture.md");
    // The row that begins with this.
    let row = |first: &str| {
        let row = format!("| {first} |");
        let row = text.lines().find(|line| line.starts_with(&row));
        let row = row.unwrap_or_else(|| panic!("there is no row for {first}"));
        row.trim_matches(['|', ' '])
            .split(" | ")
            .collect::<Vec<_>>()
    };
    let sorted = |cell: &str| {
        let mut kinds: Vec<_> = cell.split(", ").collect();
        kinds.sort();
        kinds.join(", ")
    };
    let kinds = |counts: &dyn Fn(Port, Kind) -> bool, ports: &[Port]| {
        let some = |kind: &&Kind| ports.iter().any(|port| counts(*port, **kind));
        let some = Kind::ALL.iter().filter(some);
        let mut kinds: Vec<_> = some.map(|kind| format!("`{kind}`")).collect();
        kinds.sort();
        kinds.join(", ")
    };
    let all = Kind::ALL.iter().flat_map(|kind| kind.permissions());
    for permission in all.collect::<HashSet<_>>() {
        let has = |port: Port, kind| port.permissions(kind).contains(permission);
        let [.., who] = row(&format!("`{permission:?}`"))[..] else {
            panic!("{permission:?}");
        };
        assert_eq!(sorted(who), kinds(&has, &Port::ALL), "{permission:?}");
    }
    let counts = |port: Port, kind| !port.permissions(kind).is_empty();
    for (service, port) in [
        ("`agent`", Port::Agent),
        ("`leader-server`", Port::LeaderServer),
        ("`test --api-port`, `leader --metrics-port`", Port::Test),
    ] {
        let [_, _, who, signed_by] = row(service)[..] else {
            panic!("{service}");
        };
        assert_eq!(sorted(who), kinds(&counts, &[port]), "{service}");
        let expected = match port.has_users() {
            true => "The CA of this leader for its users",
            false => "The CA of the cluster",
        };
        assert!(signed_by.starts_with(expected), "{service}: {signed_by}");
    }
}

/// Options that a manual page mentions which are those of another command.
const OF_ANOTHER_COMMAND: &[(&str, &str, &str)] = &[
    ("man/netanvil-cli-leader.1.scd", "--artifact-dir", "agent"),
    ("man/netanvil-cli-leader.1.scd", "--cpu-layout", "agent"),
    ("man/netanvil-cli-leader.1.scd", "--node-id", "agent"),
    // It says who has to be reached by which address, and what needs a certificate.
    ("man/netanvil-cli-certs.1.scd", "--workers", "leader"),
    ("man/netanvil-cli-certs.1.scd", "--metrics-port", "leader"),
    ("man/netanvil-cli-certs.1.scd", "--api-port", "test"),
    // What users have to do when the CA is another one.
    ("man/netanvil-cli-certs.1.scd", "--ca-fingerprint", "login"),
    // Its examples begin with a user.
    ("man/netanvil-cli-leader-server.1.scd", "--as", "users"),
    ("man/netanvil-cli-leader-server.1.scd", "--ssh-key", "users"),
    ("man/netanvil-cli-login.1.scd", "--until", "users"),
    ("man/netanvil-cli-login.1.scd", "--add-ssh-key", "users"),
    ("man/netanvil-cli-login.1.scd", "--end-logins", "users"),
    ("man/netanvil-cli-login.1.scd", "--leader", "watch"),
    ("man/netanvil-cli-watch.1.scd", "--dashboard", "test"),
    ("man/netanvil-cli-watch.1.scd", "--out", "login"),
    ("man/netanvil-dashboard.7.scd", "--leader", "watch"),
];

/// The manual page of a command, which some share.
fn page_of(command: &str) -> String {
    let command = match command {
        "logout" => "login",
        command => command,
    };
    format!("man/netanvil-cli-{command}.1.scd")
}

fn options(command: &clap::Command) -> BTreeSet<String> {
    let args = command.get_arguments().filter(|arg| !arg.is_hide_set());
    args.filter_map(|arg| arg.get_long())
        .map(|long| format!("--{long}"))
        .collect()
}

/// Those of its subcommands, too.
fn all_options(command: &clap::Command) -> BTreeSet<String> {
    let mut all = options(command);
    all.extend(command.get_subcommands().flat_map(all_options));
    all
}

/// The options that a page names, and whether it names a group like `--ramp-*`.
fn named_options(text: &str) -> BTreeSet<(usize, String, bool)> {
    let mut named = BTreeSet::new();
    // `check_curl` knows the options of the others.
    let is_ours = |line: &str| !line.trim_start().starts_with("curl ");
    for (i, line) in text.lines().enumerate().filter(|(_, line)| is_ours(line)) {
        let line = unescape(line);
        for (start, _) in line.match_indices("--") {
            let before = line[..start].chars().next_back();
            let rest = &line[start + 2..];
            let end = rest
                .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
                .unwrap_or(rest.len());
            let name = &rest[..end];
            if before == Some('-') || !name.starts_with(|c: char| c.is_ascii_lowercase()) {
                continue;
            }
            let is_group = name.ends_with('-');
            named.insert((i + 1, format!("--{name}"), is_group));
        }
    }
    named
}

/// The pages that other pages refer to for groups of options.
const REFERENCES: &[&str] = &[
    "man/netanvil-protocols.7.scd",
    "man/netanvil-rate-control.7.scd",
];

/// The lines of a page before its examples: that an example uses an option does
/// not describe it.
fn description(page: &str) -> impl Iterator<Item = &str> {
    page.lines().take_while(|line| *line != "# EXAMPLES")
}

/// Whether a line is the heading of an entry, for one option or for several, as
/// in `*--a* _N_, *--b* _N_`. A sentence that begins with an option goes on in
/// words, and is no heading.
fn is_heading(line: &str) -> bool {
    line.starts_with("*-") && line.ends_with(['*', '_', ')'])
}

fn has_entry(page: &str, option: &str) -> bool {
    let entry = format!("*{option}*");
    description(page).any(|line| is_heading(line) && unescape(line).contains(&entry))
}

/// Whether the option is in an indented list, such as `*TCP*: *--a*, *--b*`.
fn is_listed(page: &str, option: &str) -> bool {
    let entry = format!("*{option}*");
    description(page).any(|line| line.starts_with("\t*") && unescape(line).contains(&entry))
}

#[test]
fn manual_pages_name_all_options_and_no_others() {
    let mut cli = Cli::command();
    cli.build();
    let server = netanvil_test_servers::cli::command();
    let of = |name: &str| all_options(cli.find_subcommand(name).unwrap());
    let test_and_leader: BTreeSet<_> = of("test").union(&of("leader")).cloned().collect();

    // Page, what has to be in it, and what may be.
    let mut pages = vec![
        ("man/netanvil-cli.1.scd", options(&cli), all_options(&cli)),
        (
            "man/netanvil-test-server.1.scd",
            all_options(&server),
            all_options(&server),
        ),
        (
            "man/netanvil-protocols.7.scd",
            BTreeSet::new(),
            test_and_leader.clone(),
        ),
        (
            "man/netanvil-rate-control.7.scd",
            BTreeSet::new(),
            test_and_leader.clone(),
        ),
        (
            "man/netanvil-dashboard.7.scd",
            BTreeSet::new(),
            test_and_leader,
        ),
    ];
    let commands = [
        "test",
        "agent",
        "leader",
        "leader-server",
        "watch",
        "certs",
        "users",
        "login",
        "logout",
    ];
    let names = commands.map(page_of);
    for (name, page) in commands.iter().zip(&names) {
        // --debug is in netanvil-cli(1).
        let mut required = of(name);
        required.remove("--debug");
        required.remove("--help");
        let mut allowed = of(name);
        // It says which fields of a test are which options.
        if *name == "leader-server" {
            allowed.extend(of("leader"));
        }
        for (other, _) in commands.iter().zip(&names).filter(|(_, p)| *p == page) {
            allowed.extend(of(other));
        }
        pages.push((page.as_str(), required, allowed));
    }
    let listed: BTreeSet<_> = pages.iter().map(|(page, ..)| page.to_string()).collect();
    assert_eq!(
        listed,
        manual_pages().into_iter().collect(),
        "a new manual page, or one for a new command, has to be added here"
    );
    for sub in cli.get_subcommands().filter(|c| c.get_name() != "help") {
        assert!(commands.contains(&sub.get_name()), "{sub} has no page");
    }

    let mut failures = Vec::new();
    for (page, required, mut allowed) in pages {
        allowed.extend(["--help".into(), "--version".into(), "--debug".into()]);
        let text = read(page);
        let named = named_options(&text);
        for option in required {
            let is_built_in = option == "--help" || option == "--version";
            // A mention is not enough: it takes an entry here, or a place
            // in a list that refers to a page with the entry.
            let is_described = has_entry(&text, &option)
                || is_listed(&text, &option)
                    && REFERENCES.iter().any(|p| has_entry(&read(p), &option));
            if !is_built_in && !is_described {
                failures.push(format!("{page}: {option} is missing"));
            }
        }
        for (line, name, is_group) in &named {
            let exists = if *is_group {
                allowed.iter().any(|option| option.starts_with(name))
            } else {
                allowed.contains(name)
            };
            let elsewhere = OF_ANOTHER_COMMAND.iter().any(|(p, option, command)| {
                *p == page && option == name && of(command).contains(name)
            });
            if !exists && !elsewhere {
                failures.push(format!("{page}:{line}: {name} is no option here"));
            }
        }
    }
    report("problems with options in manual pages", failures);
}

/// The options of a command and of its subcommands that have a default, which is
/// known to the parser or said in the help. Subcommands can have different ones.
fn defaults(command: &clap::Command) -> BTreeMap<String, BTreeSet<String>> {
    let mut all: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for arg in command.get_arguments().filter(|arg| !arg.is_hide_set()) {
        let known = arg.get_default_values().iter();
        let known: Vec<_> = known.map(|value| value.to_string_lossy()).collect();
        let help = arg.get_help().map(|help| help.to_string());
        let help = help.unwrap_or_default();
        let said = help.split_once("[default: ");
        let default = match said.and_then(|(_, rest)| rest.split_once(']')) {
            Some((said, _)) => said.to_string(),
            None if arg.get_action().takes_values() && !known.is_empty() => known.join(" "),
            None => continue,
        };
        if let Some(long) = arg.get_long() {
            all.entry(format!("--{long}")).or_default().insert(default);
        }
    }
    for (option, values) in command.get_subcommands().flat_map(defaults) {
        all.entry(option).or_default().extend(values);
    }
    all
}

/// The entries of a manual page that are about a single option: its name, and
/// the text in one line without emphasis.
fn entries(page: &str) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut is_inside = false;
    for line in description(page) {
        if is_heading(line) {
            let named = named_options(line);
            // Such as `*--a*, *--b*`.
            is_inside = named.len() == 1;
            entries.extend(
                named
                    .into_iter()
                    .take(1)
                    .filter(|_| is_inside)
                    .map(|(_, option, _)| (option, String::new())),
            );
        } else if is_inside && (line.starts_with('\t') || line.is_empty()) {
            let (_, text) = entries.last_mut().unwrap();
            text.push_str(&unescape(line.trim_start()).replace(['_', '*'], ""));
            text.push(' ');
        } else {
            is_inside = false;
        }
    }
    entries
}

/// What an entry says after `Default: `, up to the end of the sentence.
fn stated_default(entry: &str) -> Option<&str> {
    let (_, rest) = entry.split_once("Default: ")?;
    rest.split_once(". ").map(|(stated, _)| stated.trim_end())
}

#[test]
fn manual_pages_give_the_defaults_of_the_program() {
    let mut cli = Cli::command();
    cli.build();
    let mut pages = vec![(
        "man/netanvil-test-server.1.scd".to_string(),
        defaults(&netanvil_test_servers::cli::command()),
    )];
    for command in cli.get_subcommands().filter(|c| c.get_name() != "help") {
        pages.push((page_of(command.get_name()), defaults(command)));
    }
    let mut failures = Vec::new();
    for (page, defaults) in &pages {
        // What a page leaves to another is in that one.
        let is_for_tests = defaults.contains_key("--rate-mode");
        let more = REFERENCES.iter().filter(|_| is_for_tests);
        let files = std::iter::once(page.as_str()).chain(more.copied());
        let stated: Vec<_> = files
            .flat_map(|file| {
                let entries = entries(&read(file)).into_iter();
                entries.map(move |(option, text)| (file.to_string(), option, text))
            })
            .collect();
        for (option, defaults) in defaults {
            let found = stated.iter().filter(|(_, name, _)| name == option);
            let mut found: Vec<_> = found.collect();
            // One of `leader` that has an entry together with others.
            if found.is_empty() && has_entry(&read(page), option) {
                let test = "man/netanvil-cli-test.1.scd";
                assert!(entries(&read(test)).iter().any(|(name, _)| name == option));
                continue;
            }
            found.retain(|(file, _, text)| {
                let default = stated_default(text);
                let is_right = default.is_some_and(|stated| {
                    let is_it = |d: &String| {
                        // Nothing would check what a page adds in the same sentence.
                        stated == d.replace(['_', '*'], "")
                    };
                    defaults.iter().any(is_it)
                });
                if !is_right {
                    failures.push(format!(
                        "{file}, {option}: the default is {defaults:?}, not {default:?}"
                    ));
                }
                is_right
            });
            if found.is_empty() {
                failures.push(format!("{page}, {option}: no default, it is {defaults:?}"));
            }
        }
        for (file, option, text) in &stated {
            if let (None, Some(default)) = (defaults.get(option), stated_default(text)) {
                failures.push(format!("{file}, {option}: there is no default {default}"));
            }
        }
    }
    failures.sort();
    failures.dedup();
    report("wrong defaults", failures);
}

/// The entry of an option in a manual page: its indented lines.
fn entry(page: &str, option: &str) -> String {
    let start = format!("*{option}*");
    let lines = page.lines().skip_while(|line| !line.starts_with(&start));
    let lines = lines.skip(1);
    let lines = lines.take_while(|line| line.is_empty() || line.starts_with('\t'));
    lines.collect::<Vec<_>>().join("\n")
}

/// The first paragraph of a document that has this in one of its lines.
fn paragraph_with(file: &str, part: &str) -> String {
    let text = read(file);
    let paragraph = text.split("\n\n").find(|p| p.contains(part));
    paragraph
        .unwrap_or_else(|| panic!("{file}: no paragraph has {part:?}"))
        .into()
}

/// The paragraph of a document that begins with this.
fn paragraph(file: &str, start: &str) -> String {
    let text = read(file);
    let mut found = text.split("\n\n").filter(|p| p.starts_with(start));
    let paragraph = found.next();
    paragraph
        .unwrap_or_else(|| panic!("{file}: no paragraph begins with {start:?}"))
        .into()
}

#[test]
fn lists_of_protocols_and_plugin_types_are_complete() {
    let schemes = Protocol::ALL.iter().flat_map(|p| p.facts().schemes);
    let schemes: Vec<_> = schemes.map(|s| format!("{}://", s.name)).collect();
    let types = || PluginType::ALL.iter().map(|t| t.facts());
    let extensions: Vec<_> = types()
        .filter_map(|t| t.extension)
        .map(|e| format!(".{e}"))
        .collect();
    let quoted = |quote: &str, names: Vec<String>| -> Vec<String> {
        let names = names.iter().map(|name| format!("{quote}{name}{quote}"));
        names.collect()
    };
    let names: Vec<_> = types().map(|t| t.name.to_string()).collect();
    let in_json: Vec<_> = PluginType::ALL.iter().map(|t| format!("{t:?}")).collect();

    let plugins = "docs/plugins.md";
    let mut lists = vec![
        (
            "man/netanvil-protocols.7.scd, URL SCHEMES".to_string(),
            {
                let page = read("man/netanvil-protocols.7.scd");
                let (_, section) = page.split_once("# URL SCHEMES").unwrap();
                section.split("\n# ").next().unwrap().to_string()
            },
            schemes.clone(),
        ),
        (
            format!("{plugins}, protocols"),
            paragraph(plugins, "The scheme of `--url`"),
            schemes,
        ),
        (
            format!("{plugins}, types"),
            paragraph(plugins, "The `--plugin-type` flag"),
            [quoted("`", names.clone()), quoted("`", extensions.clone())].concat(),
        ),
        (
            format!("{plugins}, types in JSON"),
            paragraph(plugins, "In a test for a leader daemon"),
            quoted("`", in_json),
        ),
    ];
    for page in [
        "man/netanvil-cli-test.1.scd",
        "man/netanvil-cli-leader.1.scd",
    ] {
        let text = read(page);
        for (option, items) in [("--plugin", &extensions), ("--plugin-type", &names)] {
            let place = format!("{page}, {option}");
            lists.push((place, entry(&text, option), quoted("_", items.clone())));
        }
    }
    report_incomplete(lists);
}

/// Places with a list, what is written there, and what has to be in it.
fn report_incomplete(lists: Vec<(String, String, Vec<String>)>) {
    let mut failures = Vec::new();
    for (place, text, items) in lists {
        let missing = items.iter().filter(|item| !text.contains(*item));
        failures.extend(missing.map(|item| format!("{place}: {item} is missing")));
    }
    report("incomplete lists", failures);
}

#[test]
fn lists_of_rate_modes_and_metrics_are_complete() {
    let quoted = |names: Vec<&str>| names.iter().map(|name| format!("_{name}_")).collect();
    let modes: Vec<_> = RateMode::ALL.iter().map(|mode| mode.name()).collect();
    let metrics: Vec<_> = Counted::ALL.iter().map(|metric| metric.name()).collect();
    let mut lists = Vec::new();
    for (page, options) in [
        (
            "man/netanvil-cli-test.1.scd",
            &["--rate-mode", "--require"][..],
        ),
        ("man/netanvil-cli-leader.1.scd", &["--rate-mode"]),
        ("man/netanvil-rate-control.7.scd", &["--rate-mode"]),
    ] {
        let text = read(page);
        for option in options {
            let names = match *option {
                "--require" => metrics.clone(),
                _ => modes.clone(),
            };
            lists.push((
                format!("{page}, {option}"),
                entry(&text, option),
                quoted(names),
            ));
        }
    }
    let command = Cli::command();
    let test = command.find_subcommand("test").unwrap();
    let mode = test.get_arguments().find(|a| a.get_id() == "rate_mode");
    let help = mode.unwrap().get_help().unwrap().to_string();
    let in_help = modes.iter().map(|name| format!("{name:?}")).collect();
    lists.push(("the help on --rate-mode".into(), help, in_help));
    report_incomplete(lists);
}

/// The part of a file under a heading, up to the next one of any level.
fn section(file: &str, heading: &str) -> String {
    let text = read(file);
    let start = format!("\n{heading}\n");
    let (_, section) = text
        .split_once(&start)
        .unwrap_or_else(|| panic!("{file}: no section {heading:?}"));
    section.split("\n#").next().unwrap().into()
}

/// The cells of the tables in a text, row by row.
fn cells(text: &str) -> impl Iterator<Item = Vec<&str>> {
    let rows = text.lines().filter(|l| l.trim_start().starts_with('|'));
    rows.map(|row| row.split('|').map(str::trim).collect())
}

#[test]
fn tables_of_protocols_say_what_the_program_does() {
    let plugins = "docs/plugins.md";
    let architecture = "docs/architecture.md";
    let shapes = section(plugins, "### Protocol Detection");
    let reference = section(plugins, "### Lua Plugin");
    let output = section(plugins, "### WASM Plugin");
    let support = section(plugins, "### Protocol Support by Plugin Type");
    let crates = section(architecture, "## Protocols");
    let mut failures = Vec::new();
    let mut expect = |is_right: bool, what: String| {
        if !is_right {
            failures.push(what);
        }
    };

    let columns = cells(&support).next().unwrap();
    for protocol in Protocol::ALL {
        let facts = protocol.facts();
        let schemes = facts.schemes.iter().map(|s| format!("`{}://`", s.name));
        let schemes = schemes.collect::<Vec<_>>().join(", ");
        let title = facts.title;
        let has_shape = cells(&shapes).any(|row| row[1] == schemes && row[2] == title);
        expect(
            has_shape,
            format!("{plugins}: no shape for {title}, {schemes}"),
        );
        let is_described = reference.contains(&format!("\n{title} ({schemes}):\n"));
        expect(is_described, format!("{plugins}: no reference for {title}"));
        let has_fields = cells(&output).any(|row| row[1].split(", ").any(|name| name == title));
        expect(
            has_fields,
            format!("{plugins}: no fields in WASM for {title}"),
        );
        let name = format!("`netanvil-{}`", facts.name);
        let has_crate = cells(&crates).any(|row| row[1].starts_with(title) && row[2] == name);
        expect(has_crate, format!("{architecture}: no row for {title}"));
        expect(
            columns.contains(&title),
            format!("{plugins}: support of {title} by plugins"),
        );
    }
    for plugin in PluginType::ALL {
        let facts = plugin.facts();
        let is_it = |name: &str| PluginType::from_name(name) == Some(*plugin);
        let Some(row) = cells(&support).find(|row| is_it(row[1])) else {
            expect(false, format!("{plugins}: support by {}", facts.name));
            continue;
        };
        for (column, answer) in columns.iter().zip(&row).skip(2) {
            let supported = !facts.only_http || *column == Protocol::Http.facts().title;
            let expected = if supported { "Yes" } else { "No" };
            expect(
                column.is_empty() || *answer == expected,
                format!("{plugins}: {column} with {} is {answer}", facts.name),
            );
        }
    }
    report("wrong tables", failures);
}

/// The row of a table that has this in its first or in another column.
fn row(file: &str, cell: &str) -> String {
    let text = read(file);
    let mut found = text
        .lines()
        .filter(|l| l.starts_with('|') && l.contains(cell));
    let row = found.next();
    row.unwrap_or_else(|| panic!("{file}: no row with {cell:?}"))
        .into()
}

/// A file, a part of it, and what that has to say.
type Place = (&'static str, String, Vec<String>);

fn limits_of_services() -> Vec<Place> {
    let architecture = "docs/architecture.md";
    let (connections, of_one) = (
        Service::MAX_CONNECTIONS,
        Service::MAX_CONNECTIONS_PER_CLIENT,
    );
    let unproven = Service::MAX_UNPROVEN_CONNECTIONS;
    let (head, body) = (Service::MAX_HEAD_BYTES / 1024, MAX_BODY_BYTES / 1024 / 1024);
    let command = MAX_COMMAND_BYTES / 1024;
    let waiting = TestQueue::MAX_WAITING_MEMORY / 1024 / 1024;
    let tests = format!("{},000 tests", TestQueue::MAX_WAITING_TESTS / 1000);
    let targets = format!("{},000 targets", TestQueue::MAX_TARGETS / 1000);
    let values = format!("{},000,000 values", MAX_VALUES / 1_000_000);
    let (proof, for_body) = (
        Service::PROOF_TIMEOUT.as_secs(),
        Service::BODY_TIMEOUT.as_secs(),
    );
    let mut places: Vec<Place> = [
        (
            "| Connections of clients that have proven",
            format!("| {connections}, and {of_one} from one address "),
        ),
        ("| Other connections |", format!("but at most {unproven}, ")),
        ("| Head of a request |", format!("| {head} KiB |")),
        (
            "| Time for a TLS handshake",
            format!("| {proof} seconds in total |"),
        ),
        (
            "| Body |",
            format!(
                "then {command} KiB, or {body} MiB [where one can be large](#limits-for-large-tests), \
                 within {for_body} seconds."
            ),
        ),
    ]
    .map(|(cell, limit)| (architecture, row(architecture, cell), vec![limit]))
    .into();
    let probes = format!(
        "{} connections, of which a random one is closed for a new one, with {} seconds and {} KiB \
         each.",
        HealthPort::MAX_CONNECTIONS,
        HealthPort::TIMEOUT.as_secs(),
        HealthPort::MAX_HEAD_BYTES / 1024
    );
    let (in_line, at_once) = (Service::WAITING_CONNECTIONS, Service::ACCEPTED_AT_ONCE);
    places.push((
        architecture,
        paragraph_with(architecture, "connections wait until they are accepted"),
        vec![
            format!("At most {in_line} connections wait"),
            format!("accepts {at_once} connections"),
            format!("waits for {} steps", in_line / at_once),
        ],
    ));
    let (known, kept) = (
        Service::KNOWN_CLIENTS,
        Service::KEPT_CONNECTIONS_PER_CERTIFICATE,
    );
    let stuck = Service::STUCK.as_secs();
    places.extend(
        [
            (
                "- Bodies of `POST /tests`",
                format!("has not moved for {stuck} seconds"),
            ),
            (
                "- Bodies of `POST /tests`",
                format!("for up to {for_body} seconds"),
            ),
            ("**Health.**", probes),
            (
                "The service remembers",
                format!("remembers {known} addresses, for each certificate the last {kept}."),
            ),
            (
                "With one certificate, somebody keeps",
                format!("at most {kept} connections"),
            ),
            (
                "1. of the certificate with the most connections",
                format!("more than {kept} and more than"),
            ),
            (
                "1. of the certificate with the most connections",
                format!("fewer than {kept};"),
            ),
            (
                "So connections that somebody opens",
                format!("With {unproven} places"),
            ),
        ]
        .map(|(start, limit)| (architecture, paragraph(architecture, start), vec![limit])),
    );

    let large = |start, limits: &[String]| {
        let place = paragraph(architecture, start);
        (architecture, place, limits.to_vec())
    };
    places.extend([
        large(
            "A test can contain a plugin, a body",
            &[format!("can have up to {body} MiB.")],
        ),
        large(
            "- Bodies of `POST /tests`",
            &[
                format!("can have up to {body} MiB, and all others up to {command} KiB"),
                format!("Each endpoint has {} places", Service::LARGE_BODIES),
                format!("within {for_body} seconds is refused"),
                values.clone(),
                format!("They can take up to {waiting} MiB of memory together"),
                format!("at most {targets}"),
                format!("- {tests} of one person can wait"),
            ],
        ),
    ]);
    let daemon = "man/netanvil-cli-leader-server.1.scd";
    let limits = [
        format!("{command} KiB"),
        format!("{body} MiB and {values}"),
        format!("{waiting} MiB of memory together"),
        tests,
        targets,
    ];
    places.push((
        daemon,
        paragraph(daemon, "A request that is refused"),
        limits.into(),
    ));
    let agent = "man/netanvil-cli-agent.1.scd";
    places.push((
        agent,
        paragraph(agent, "The body of a test can have"),
        vec![format!("{body} MiB and {values}")],
    ));

    // The manual page has the settings for probes that are in the example.
    let example = read("examples/kubernetes.yaml");
    let settings = example.lines().map(str::trim).filter(|line| {
        let names = ["timeoutSeconds:", "periodSeconds:", "failureThreshold:"];
        names.iter().any(|name| line.starts_with(name))
    });
    let settings: Vec<_> = settings.map(|setting| format!("_{setting}_")).collect();
    assert_eq!(settings.len(), 6, "{settings:?}");
    places.push((agent, section(agent, "# HEALTH OPTIONS"), settings));
    places
}

/// The table of what is kept longer than a request.
fn limits_of_what_is_kept() -> Vec<Place> {
    let architecture = "docs/architecture.md";
    let thousand = |n: usize| format!("{},{:03}", n / 1000, n % 1000);
    let name = SignalName::MAX_BYTES;
    let (signals, seconds) = (MAX_SIGNALS, SIGNAL_LIFETIME.as_secs());
    let headers = MAX_HEADER_VALUE_BYTES / 1024;
    let mut places: Vec<Place> = [
        (
            "| Error of a test |",
            vec![format!("| {} KiB.", MAX_ERROR_BYTES / 1024)],
        ),
        (
            "| Tracked headers and headers with signals |",
            vec![
                format!("| {} each", thousand(MAX_HEADERS)),
                format!("up to {name} bytes"),
            ],
        ),
        (
            "| Values of the tracked headers |",
            vec![format!("{headers} KiB for all headers together")],
        ),
        (
            "| Criteria |",
            vec![format!("| {} per test", thousand(MAX_CRITERIA))],
        ),
        (
            "| Constraints |",
            vec![format!(
                "| {MAX_CONSTRAINTS} per test, with IDs of up to {name} bytes"
            )],
        ),
        (
            "| Signals from outside |",
            vec![
                format!("up to {name} bytes"),
                format!("{signals} different ones per test within {seconds} seconds"),
            ],
        ),
        (
            "| Line of the log |",
            vec![
                format!("| {} KiB.", crate::log_limits::LONGEST_LINE / 1024),
                format!(
                    "{} lines per minute",
                    thousand(crate::log_limits::MOST_LINES as usize)
                ),
            ],
        ),
    ]
    .map(|(start, limits)| (architecture, row(architecture, start), limits))
    .into();
    let rate = "man/netanvil-rate-control.7.scd";
    places.push((
        rate,
        paragraph(rate, "Signals can also be pushed"),
        vec![
            format!("for at most {seconds} seconds"),
            format!("{signals} different ones"),
        ],
    ));
    let overview = "man/netanvil-cli.1.scd";
    places.push((
        overview,
        paragraph(overview, "*RUST_LOG*"),
        vec![
            format!("{} KiB", crate::log_limits::LONGEST_LINE / 1024),
            format!("{} lines", thousand(crate::log_limits::MOST_LINES as usize)),
        ],
    ));
    places
}

fn limits_of_records() -> Vec<Place> {
    let (architecture, daemon) = (
        "docs/architecture.md",
        "man/netanvil-cli-leader-server.1.scd",
    );
    let certs = "man/netanvil-cli-certs.1.scd";
    let pause = match Audit::PAUSE.as_secs() {
        60 => "minute".into(),
        seconds => format!("{seconds} seconds"),
    };
    assert_eq!(Service::CHANGES_PERIOD, Audit::PAUSE);
    let (most, logins) = (Service::MAX_CHANGES, Service::MAX_LOGINS);
    // For each of those that are told apart, and for the others of both kinds.
    let a_day = |lines: usize| {
        let bytes = lines * 24 * 60 * Audit::LONGEST_LINE;
        format!("{} MB", bytes.div_ceil(10_000_000) * 10)
    };
    let of_signals = a_day(Audit::DIFFERENT + 2);
    let at_most_one = format!("at most one line per {pause}");
    let different = format!("{} different ones", Audit::DIFFERENT);
    let (changes, signals) = (TestInfo::KEPT_CHANGES, TestInfo::KEPT_SIGNALS);
    let changes = format!("first {changes} changes, at most {signals} of them signals");
    vec![
        (
            architecture,
            paragraph(
                architecture,
                "Only refusals and signals can come in any number.",
            ),
            vec![at_most_one.clone(), different.clone()],
        ),
        (
            architecture,
            paragraph(architecture, "Nothing else is left out or put together"),
            vec![format!("{most} changes within a {pause}")],
        ),
        (
            architecture,
            paragraph(architecture, "Logins have the same limit"),
            vec![format!("a line has {} bytes", Audit::LONGEST_LINE)],
        ),
        (
            architecture,
            row(architecture, "| Signals and refusals |"),
            vec![format!("| {of_signals} |")],
        ),
        (
            architecture,
            row(architecture, "| Changes other than signals |"),
            vec![format!("| {} |", a_day(most))],
        ),
        (
            architecture,
            row(architecture, "| Logins |"),
            vec![format!("| {} |", a_day(logins))],
        ),
        (
            daemon,
            paragraph(daemon, "Refusals and signals can come in any number."),
            vec![format!("at most {of_signals} a day")],
        ),
        (
            architecture,
            row(architecture, "| Changes of one person |"),
            vec![
                format!("| {most} within a {pause}"),
                format!("{logins} logins"),
            ],
        ),
        (
            "man/netanvil-cli-test.1.scd",
            paragraph("man/netanvil-cli-test.1.scd", "A request that is refused"),
            vec![format!("more than {most} of one client within a {pause}")],
        ),
        (
            architecture,
            row(architecture, "`method`, `path`"),
            vec![format!("cut after {} bytes", Audit::LONGEST_TEXT)],
        ),
        (
            architecture,
            paragraph(architecture, "A refused login has the reason"),
            vec![format!("cut after {} bytes", Audit::LONGEST_REASON)],
        ),
        (
            architecture,
            paragraph(architecture, "A client whose certificate has ended"),
            vec![format!("share one line per {pause}")],
        ),
        (
            architecture,
            paragraph(architecture, "A test also keeps who has cancelled it"),
            vec![changes.clone()],
        ),
        (
            daemon,
            section(daemon, "# AUDIT LOG"),
            vec![
                at_most_one,
                different,
                changes,
                format!("{most} changes within a {pause}"),
                format!("{logins} logins within a {pause}"),
            ],
        ),
        (
            certs,
            paragraph(certs, "The log of the service says whom it has refused"),
            vec![format!("at most one per {pause}")],
        ),
    ]
}

fn limits_of_certificates() -> Vec<Place> {
    let page = "man/netanvil-cli-certs.1.scd";
    let longest = Lifetime::longest;
    let of_kind = |kind| format!("- *{kind}*: at most {}, ", longest(kind));
    let mut lifetimes: Vec<_> = certs::kinds().map(of_kind).collect();
    lifetimes.extend([
        format!("are valid for {} ", Lifetime::CA),
        format!("begin {} in the past", Lifetime::HEAD_START),
    ]);
    // A sentence goes on in the next line of a comment.
    let comments = |file: &str| read(file).replace("\n# ", " ");
    let (prometheus, readme) = ("examples/prometheus.yml", "README.md");
    let kubernetes = "examples/kubernetes.yaml";
    let (architecture, migration) = ("docs/architecture.md", "docs/migration.md");
    let (agent, leader, daemon) = (
        "man/netanvil-cli-agent.1.scd",
        "man/netanvil-cli-leader.1.scd",
        "man/netanvil-cli-leader-server.1.scd",
    );
    let watch = "man/netanvil-cli-watch.1.scd";
    let again = format!("files again every {} seconds", Files::READ_AGAIN.as_secs());
    let look = format!("very {} seconds", LOOK_AGAIN.as_secs());
    let mut places: Vec<Place> = [
        (architecture, "**While certificates are in use.**", &again),
        (agent, "The agent reads its files again", &again),
        (leader, "A test that would take longer", &again),
        (daemon, "The daemon reads its files again", &again),
        (page, "What runs reads its files again", &again),
        (watch, "\tThis reads the files again", &again),
        (
            architecture,
            "Agents get the list from their leaders.",
            &look,
        ),
        (daemon, "Every 60 seconds, also between tests,", &look),
        (page, "From then on, these machines refuse", &look),
    ]
    .map(|(page, start, limit)| (page, paragraph(page, start), vec![limit.clone()]))
    .into();
    places.extend([
        (
            architecture,
            paragraph(architecture, "Agents get the list from their leaders."),
            vec![format!("up to {} MB", files::MAX_BYTES >> 20)],
        ),
        (
            architecture,
            paragraph(architecture, "A list of a CA in between may fill"),
            vec![
                format!("may fill {} KiB", Files::ROOM_FOR_ONE_CA / 1024),
                format!("together {} KiB, half", Files::ROOM_FOR_CAS_BETWEEN / 1024),
            ],
        ),
        (
            page,
            paragraph_with(page, "A list of such a CA that comes from a leader"),
            vec![
                format!("may have {} KiB", Files::ROOM_FOR_ONE_CA / 1024),
                format!("fit into {} KiB", Files::ROOM_FOR_CAS_BETWEEN / 1024),
            ],
        ),
        (
            architecture,
            paragraph(architecture, "- A service checks the certificate"),
            vec![format!(
                "for {} minutes",
                Files::LONGEST_LOOK.as_secs() / 60
            )],
        ),
        (
            architecture,
            paragraph(architecture, "**Who has used an agent.**"),
            vec![format!("for up to {MAX_LEADERS} names")],
        ),
        (
            architecture,
            paragraph(architecture, "What an agent says about itself"),
            vec![
                format!("at most {MAX_WORD_BYTES} bytes"),
                format!("has {MAX_CA_NAME_BYTES},"),
                format!("has {} KiB", MAX_ANSWER_BYTES / 1024),
            ],
        ),
        (
            page,
            paragraph(
                page,
                "It looks for others in the directory of its own files",
            ),
            vec![format!("more than {} files", Files::MAX_SEARCHED)],
        ),
        (
            architecture,
            paragraph(architecture, "**Keys beside plugins.**"),
            vec![format!("more than {} files", Files::MAX_SEARCHED)],
        ),
        (
            architecture,
            row(architecture, "| Other certificates that come with"),
            vec![format!("| {}: those of the CAs", Files::MOST_OTHERS)],
        ),
        (
            page,
            section(page, "# FILES"),
            vec![format!("at most {} other", Files::MOST_OTHERS)],
        ),
        (
            page,
            section(page, "# WHEN A CONNECTION FAILS"),
            vec![format!("more than {} others", Files::MOST_OTHERS)],
        ),
        (page, section(page, "# LIFETIMES"), lifetimes),
        (
            page,
            section(page, "# AFTER A BREAK-IN"),
            vec![format!("which can take {},", longest(Kind::Server))],
        ),
        (
            architecture,
            row(
                architecture,
                "| Somebody with a copy of the key for the API",
            ),
            vec![format!("after {} at most", longest(Kind::Server))],
        ),
        (
            architecture,
            paragraph(architecture, "**Making certificates.**"),
            vec![
                format!("The time is {} for an agent,", longest(Kind::Agent)),
                format!("{} for a leader, both", longest(Kind::Leader)),
                format!("{} for a leader, both", longest(Kind::Server)),
                format!("{} for everybody who uses", longest(Kind::Operator)),
            ],
        ),
        (
            migration,
            paragraph(migration, "- *Everything on one machine*"),
            vec![
                format!("that of an agent after {},", longest(Kind::Agent)),
                format!("both of a leader after {}.", longest(Kind::Leader)),
                format!("both of a leader after {}.", longest(Kind::Server)),
            ],
        ),
        (
            daemon,
            paragraph(daemon, "The daemon reads its files again"),
            [Kind::Leader, Kind::Server]
                .map(|kind| format!("Both certificates end after {}.", longest(kind)))
                .into(),
        ),
        (
            page,
            section(page, "# RENEWAL"),
            vec![format!("at most {} before it ends", Lifetime::LAST_DAYS)],
        ),
        (
            page,
            entry(&read(page), "request"),
            vec![format!("at most {} of them", Request::MAX_ADDRESSES)],
        ),
        (
            page,
            entry(&read(page), "--name"),
            vec![format!("in up to {} characters", Name::MAX_LENGTH)],
        ),
        (
            readme,
            paragraph(readme, "The output of each command says how to go on"),
            vec![format!("that of a leader after {},", longest(Kind::Leader))],
        ),
        (
            prometheus,
            comments(prometheus),
            vec![format!(
                "The next one is needed {} later:",
                longest(Kind::Metrics)
            )],
        ),
        (
            kubernetes,
            comments(kubernetes),
            vec![
                format!(
                    "for its agents and for its API, end after {},",
                    longest(Kind::Leader)
                ),
                format!("and for its API, end after {},", longest(Kind::Server)),
                format!("that of the agents ends after {}.", longest(Kind::Agent)),
            ],
        ),
    ]);
    places
}

fn limits_of_logins() -> Vec<Place> {
    let architecture = "docs/architecture.md";
    let (users, login, watch, daemon) = (
        "man/netanvil-cli-users.1.scd",
        "man/netanvil-cli-login.1.scd",
        "man/netanvil-cli-watch.1.scd",
        "man/netanvil-cli-leader-server.1.scd",
    );
    let port = vec![format!("The port is _{}_ if", commands::login::PORT)];
    let (readme, prometheus) = ("README.md", "examples/prometheus.yml");
    let life = |role| Lifetime::by_login(role).unwrap();
    let again = format!("every {} seconds", Files::READ_AGAIN.as_secs());
    let (all, of_one) = (
        Entrance::MAX_UNFINISHED,
        Entrance::MAX_UNFINISHED_PER_CLIENT,
    );
    let patience = Issuer::MINUTES;
    let reached = Connector::PATIENCE.as_secs();
    let mut places: Vec<Place> = roles()
        .map(|role| {
            let start = format!("| `{role}` |");
            // The first table with this kind is that of the certificates.
            let text = section(readme, "### Running as a daemon (server mode)");
            let row = text.lines().find(|line| line.starts_with(&start));
            let row = row.unwrap_or_else(|| panic!("{readme}: no row for {role}"));
            (readme, row.into(), vec![format!("| {} |", life(role))])
        })
        .collect();
    places.extend([
        (
            architecture,
            row(architecture, "| Logging in |"),
            vec![
                format!("One message of {} KiB ", Service::MAX_LOGIN_BYTES / 1024),
                format!("and {} seconds for all", Service::LOGIN_TIMEOUT.as_secs()),
                format!("has {} seconds for each", Issuer::PATIENCE.as_secs()),
            ],
        ),
        (
            architecture,
            paragraph(architecture, "A client gets on faster"),
            vec![
                format!("one every {} ms ", Connector::PAUSE.as_millis()),
                format!("for {reached} seconds at most"),
                format!("an agent for {} seconds", REACHED_WITHIN.as_secs_f64()),
                format!("at most {} more connections", Connector::MORE),
            ],
        ),
        (
            login,
            paragraph(login, "If the leader does not answer"),
            vec![format!("others for {reached} seconds")],
        ),
        (
            watch,
            paragraph(watch, "If the leader does not answer at the beginning"),
            vec![format!("others for {reached} seconds")],
        ),
        (
            daemon,
            paragraph(daemon, "Strangers with thousands of addresses"),
            vec![
                format!("remembers {}", Service::KNOWN_CLIENTS),
                format!("by themselves for {reached} seconds"),
            ],
        ),
        (
            architecture,
            paragraph(architecture, "A method can need several messages"),
            vec![format!("has {} threads of its own", Issuer::THREADS)],
        ),
        (
            architecture,
            row(architecture, "| Logins that need another message |"),
            vec![
                format!("| {all}, and {of_one} from one address."),
                format!("Each ends after {patience} minutes"),
            ],
        ),
        (
            daemon,
            paragraph(daemon, "To log in, somebody needs no certificate"),
            vec![
                format!("At most {all} logins can wait "),
                format!(", {of_one} of them from one address"),
                format!("longer than {patience} minutes"),
            ],
        ),
        (
            daemon,
            paragraph(daemon, "The daemon reads the list again"),
            vec![again.clone()],
        ),
        (
            users,
            paragraph(users, "The daemon does not start without a list"),
            vec![again],
        ),
        (
            users,
            section(users, "# ROLES"),
            roles()
                .map(|role| format!("- _{role}_: {}", life(role)))
                .collect(),
        ),
        (
            login,
            section(login, "# DESCRIPTION"),
            vec![
                format!("{} for an _operator_", life(Kind::Operator)),
                format!("{} for a CI job (_submitter_)", life(Kind::Submitter)),
            ],
        ),
        (login, paragraph(login, "_LEADER_\n"), port.clone()),
        (watch, paragraph(watch, "*--leader* "), port),
        (
            login,
            section(login, "# PROGRAMS"),
            vec![format!("lasts {} with", life(Kind::Metrics))],
        ),
        (
            prometheus,
            read(prometheus).replace("\n# ", " "),
            vec![format!("A login lasts {}.", life(Kind::Metrics))],
        ),
    ]);
    places
}

/// Where the documentation gives a limit in words, it is that of the program.
#[test]
fn limits_in_the_documentation_are_those_of_the_program() {
    let seconds = |limits: RangeInclusive<Duration>| limits.end().as_secs();
    let load = seconds(PluginLimits::LOAD_TIMEOUT);
    let call = seconds(PluginLimits::CALL_TIMEOUT);
    let (memory, most_memory) = PluginLimits::MEMORY_MB.into_inner();
    let default = PluginLimits::default();
    let (agent_load, agent_call) = (
        MAX_PLUGIN_LOAD_TIMEOUT.as_secs(),
        MAX_PLUGIN_CALL_TIMEOUT.as_secs(),
    );
    let (interval, most_interval) = CONTROL_INTERVALS.into_inner();
    let (interval, most_interval) = (interval.as_secs(), most_interval.as_secs());
    let (in_flight, most_in_flight) = InFlightCap::AUTO.into_inner();
    let timeout = |p: Protocol| p.facts().default_request_timeout.as_secs();
    let (lossy, other) = (timeout(Protocol::Udp), timeout(Protocol::Http));
    let default_interval = TestConfig::default().control_interval;
    let lease = lease_for(default_interval).as_secs_f64();
    let shortest_lease = lease_for(*CONTROL_INTERVALS.start()).as_secs_f64();
    let default_interval = default_interval.as_secs();
    let (setup, agent_setup) = (SETUP_TIMEOUT.as_secs(), AGENT_START_TIMEOUT.as_secs());
    let signal = SIGNAL_LIFETIME.as_secs();
    let heartbeat = MAX_HEARTBEAT.as_secs();
    // Until the leader gives up on an agent.
    let to_stop = lease_for(*CONTROL_INTERVALS.end()) + FINISH_MARGIN;
    let to_stop = to_stop.as_secs_f64().ceil();
    let tick = POLICY_TICK.as_secs();
    let growth = RateChangeLimitsConfig::default().max_increase_pct * 100.0;
    let confirm = STOP_NOW_TIMEOUT.as_secs();
    let days = MAX_DURATION.as_secs() / (24 * 60 * 60);

    let plugins = "docs/plugins.md";
    let architecture = "docs/architecture.md";
    let rate = "man/netanvil-rate-control.7.scd";
    let leader = "man/netanvil-cli-leader.1.scd";
    let daemon = "man/netanvil-cli-leader-server.1.scd";
    let agent = "man/netanvil-cli-agent.1.scd";
    let migration = "docs/migration.md";
    // The second table with these options.
    let on_agents = |option: &str| {
        let text = section(plugins, "### Distributed Mode");
        let found = text
            .lines()
            .find(|l| l.starts_with('|') && l.contains(option));
        found
            .unwrap_or_else(|| panic!("no row with {option}"))
            .to_string()
    };
    let mut places = vec![
        (
            plugins,
            row(plugins, "`--plugin-load-timeout`"),
            vec![
                format!("| {} s |", default.load_timeout.as_secs()),
                format!("up to {load} s"),
            ],
        ),
        (
            plugins,
            row(plugins, "`--plugin-call-timeout`"),
            vec![
                format!("| {} s |", default.call_timeout.as_secs()),
                format!("up to {call} s"),
            ],
        ),
        (
            plugins,
            row(plugins, "`--plugin-memory`"),
            vec![
                format!("| {} MiB |", default.memory_mb),
                format!("{memory} to {most_memory} MiB"),
            ],
        ),
        (
            plugins,
            paragraph(plugins, "The operator of an agent can lower"),
            vec![
                format!("(default {agent_load} s)"),
                format!("({agent_call} s)"),
            ],
        ),
        (
            architecture,
            paragraph(architecture, "Each worker limits its concurrent requests."),
            vec![format!("between {in_flight} and {most_in_flight}")],
        ),
        (
            architecture,
            paragraph(architecture, "The **coordinator** runs"),
            vec![format!("({interval} to {most_interval} seconds)")],
        ),
        (
            architecture,
            paragraph(architecture, "Over UDP, a request whose"),
            vec![format!("{lossy} seconds by default instead of {other}")],
        ),
        (
            rate,
            entry(&read(rate), "--control-interval"),
            vec![format!("from {interval}s to {most_interval}s")],
        ),
        (
            rate,
            entry(&read(rate), "--autotune-duration"),
            vec![
                format!("to {MIN_INTERVALS} control intervals"),
                format!("to {}s", MIN_LIMIT.as_secs()),
                format!("to {MIN_DELAYS} feedback delays"),
                format!("up to {MAX_EXTENSION} times as long"),
            ],
        ),
        (
            rate,
            paragraph(rate, "- If requests are outstanding"),
            vec![format!("held for {}s", STALL_PATIENCE.as_secs())],
        ),
        (
            rate,
            paragraph(rate, "Signals can also be pushed"),
            vec![format!("at most {signal} seconds")],
        ),
        (
            rate,
            paragraph_with(rate, "warning in the log and in the notes"),
            vec![format!("{} seconds after", WRONG_WAY_PATIENCE.as_secs())],
        ),
        (
            architecture,
            paragraph(architecture, "External signals can feed"),
            vec![format!("current for {signal} seconds")],
        ),
        (
            architecture,
            paragraph_with(architecture, "The schedule starts only when all"),
            vec![format!("not ready after {setup} seconds")],
        ),
        (
            architecture,
            paragraph(architecture, "**Deadlines.**"),
            vec![format!("may load ({agent_setup} seconds)")],
        ),
        (
            architecture,
            paragraph(architecture, "The leader asks for a report"),
            vec![format!("at least {shortest_lease} seconds")],
        ),
        (
            architecture,
            paragraph(architecture, "This is also how long an agent"),
            vec![format!("gone: {lease} seconds")],
        ),
        (
            agent,
            paragraph(agent, "A single agent binary"),
            vec![format!(
                "for {lease} seconds, or for {shortest_lease} with a control interval of 1 second"
            )],
        ),
        (
            leader,
            paragraph(leader, "An agent that fails during"),
            vec![
                format!("answer for {lease} seconds"),
                format!("default of {default_interval} seconds"),
                format!("between {shortest_lease} and {lease} seconds"),
                format!("almost {} second,", ANSWER_TIMEOUT.as_secs()),
            ],
        ),
        (
            leader,
            paragraph(leader, "Agents stop by themselves"),
            vec![format!("({lease} seconds by default)")],
        ),
        (
            daemon,
            paragraph_with(daemon, "*DELETE /tests/{id}* -- cancel"),
            vec![format!("within {confirm} seconds")],
        ),
        (
            migration,
            row(migration, "A second `DELETE /tests/{id}`"),
            vec![format!("within {confirm} seconds")],
        ),
        (
            daemon,
            paragraph(daemon, "systemd kills a service"),
            vec![format!("at least {to_stop} seconds longer")],
        ),
        (
            daemon,
            paragraph(daemon, "_max_requests_ is the exact number"),
            vec![format!("at least every {heartbeat} seconds")],
        ),
        (
            rate,
            entry(&read(rate), "--additive-increase"),
            vec![
                format!("Growth per {tick} seconds"),
                format!("of {growth}% per {tick} seconds"),
            ],
        ),
        (
            migration,
            paragraph_with(migration, "**Plugins have limits**"),
            vec![format!(
                "{} seconds to load, {} second for each call and {} MiB",
                default.load_timeout.as_secs(),
                default.call_timeout.as_secs(),
                default.memory_mb
            )],
        ),
        (
            migration,
            paragraph_with(migration, "The time limit for UDP and DNS"),
            vec![format!("is {lossy} seconds unless")],
        ),
        (
            plugins,
            on_agents("`--plugin-load-timeout`"),
            vec![
                format!("Up to {load} s |"),
                format!("Up to {agent_load} s, or"),
            ],
        ),
        (
            plugins,
            on_agents("`--plugin-call-timeout`"),
            vec![
                format!("Up to {call} s |"),
                format!("Up to {agent_call} s, or"),
            ],
        ),
        (
            plugins,
            on_agents("`--plugin-memory`"),
            vec![format!("Up to {most_memory} MiB |")],
        ),
        (
            plugins,
            on_agents("Time to load the plugin"),
            vec![
                format!("| {setup} s for the second"),
                format!("| {agent_setup} s for both"),
            ],
        ),
        (
            plugins,
            paragraph(plugins, "All but hybrid plugins are loaded twice"),
            vec![
                format!("cores have {setup} seconds"),
                format!("Agents have {agent_setup} seconds"),
            ],
        ),
        (
            rate,
            paragraph(rate, "Durations are limited"),
            vec![format!("limited to {days} days")],
        ),
        (
            leader,
            paragraph(leader, "Agents refuse tests"),
            vec![
                format!("_{agent_load}s_, _{agent_call}s_"),
                format!("has {agent_setup} seconds"),
            ],
        ),
    ];
    places.extend(limits_of_services());
    places.extend(limits_of_records());
    places.extend(limits_of_what_is_kept());
    places.extend(limits_of_certificates());
    places.extend(limits_of_logins());
    for page in [
        "man/netanvil-cli-test.1.scd",
        "man/netanvil-cli-leader.1.scd",
    ] {
        let entry = |option: &str| entry(&read(page), option);
        places.extend([
            (
                page,
                entry("--plugin-load-timeout"),
                vec![format!("at most _{load}s_")],
            ),
            (
                page,
                entry("--plugin-call-timeout"),
                vec![format!("at most _{call}s_")],
            ),
            (
                page,
                entry("--plugin-memory"),
                vec![format!("_{memory}_ to _{most_memory}_")],
            ),
            (
                page,
                entry("--max-in-flight"),
                vec![format!("between {in_flight} and {most_in_flight}")],
            ),
        ]);
    }
    let mut failures = Vec::new();
    for (file, text, expected) in places {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let missing = expected.iter().filter(|limit| !text.contains(*limit));
        failures.extend(missing.map(|limit| format!("{file}: not {limit:?}: {text}")));
    }
    report("wrong limits", failures);
}
