//! People with a home directory of their own, who run the real binary there.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

pub const PROGRAM: &str = env!("CARGO_BIN_EXE_netanvil-cli");

/// Of an SSH key. Nobody has the other half of it.
pub const PUBLIC_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8g ann@example\n";

/// Somebody with a home directory of their own, where all commands are run.
pub struct User {
    pub home: tempfile::TempDir,
}

impl User {
    pub fn new() -> Self {
        // The program shows commands with this path.
        let home = tempfile::Builder::new().prefix("it's a home ").tempdir();
        let home = home.unwrap();
        // Or else it would use that of this machine.
        let dir = home.path().join(".config/netanvil");
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700).create(dir).unwrap();
        Self { home }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
    }

    pub fn prepare(&self, mut command: Command) -> Command {
        let dir = Path::new(PROGRAM).parent().unwrap();
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
        command
            .current_dir(&self.home)
            .stdin(Stdio::null())
            .env("PATH", path)
            .env("HOME", self.home.path())
            .env("NO_COLOR", "1")
            .env_remove("RUST_LOG")
            .env_remove("NETANVIL_CERTS");
        command
    }

    /// A command with its arguments, separated by spaces.
    pub fn command(&self, args: &str) -> Command {
        let mut command = Command::new(PROGRAM);
        command.args(args.split_whitespace());
        self.prepare(command)
    }

    /// A line as somebody would type it.
    pub fn shell(&self, line: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", &format!("exec {line}")]);
        self.prepare(command)
    }

    /// Run a line that has to succeed. Returns what it says to stdout.
    pub fn run(&self, line: &str) -> String {
        let (code, stdout, stderr) = finish(&mut self.shell(line));
        assert_eq!(code, 0, "{line}: {stderr}");
        stdout
    }

    /// Run a line that has to fail, and return its message.
    pub fn refused(&self, line: &str) -> String {
        let (code, stdout, stderr) = finish(&mut self.shell(line));
        assert_eq!((code, stdout.as_str()), (1, ""), "{line}: {stderr}");
        stderr
    }

    /// Make an SSH key. Its public part is in a file with .pub at the end.
    pub fn new_ssh_key(&self, name: &str, kind: &str, passphrase: &str) {
        let mut command = Command::new("ssh-keygen");
        command.args(["-q", "-t", kind, "-N", passphrase, "-C", "", "-f", name]);
        let (code, _, stderr) = finish(&mut self.prepare(command));
        assert_eq!(code, 0, "{stderr}");
    }

    /// Run `netanvil-cli certs`. Returns its exit code, and what it says to
    /// stdout and to stderr.
    pub fn certs(&self, args: &str) -> (i32, String, String) {
        finish(&mut self.command(&format!("certs {args}")))
    }

    pub fn succeed(&self, args: &str) -> String {
        let (code, stdout, stderr) = self.certs(args);
        assert_eq!(code, 0, "{args}: {stderr}");
        stdout
    }

    /// Run what has to fail, and return its message.
    pub fn fail(&self, args: &str, expected: i32) -> String {
        let (code, stdout, stderr) = self.certs(args);
        assert_eq!((code, stdout.as_str()), (expected, ""), "{args}: {stderr}");
        stderr
    }

    /// A CA in the directory `foreign`, as somebody could have it who does not
    /// use this program.
    pub fn have_foreign_ca(&self, scope: &str) {
        let other = Self::new();
        other.succeed(&format!("init {scope} --certs made"));
        fs::create_dir(self.path("foreign")).unwrap();
        for name in ["ca.crt", "ca.key"] {
            let to = self.path("foreign").join(name);
            fs::copy(other.path("made/ca").join(name), to).unwrap();
        }
    }

    /// All files and directories with their mode and content.
    pub fn contents(&self) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
        let mut all = BTreeMap::new();
        let mut open = vec![self.home.path().to_path_buf()];
        while let Some(dir) = open.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let metadata = path.symlink_metadata().unwrap();
                if metadata.is_dir() {
                    open.push(path.clone());
                }
                let content = fs::read(&path).unwrap_or_default();
                all.insert(path, (metadata.permissions().mode() & 0o7777, content));
            }
        }
        all
    }
}

pub fn finish(command: &mut Command) -> (i32, String, String) {
    let output = command.output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    let code = output.status.code().expect("no signal");
    (code, text(output.stdout), text(output.stderr))
}

/// A process that does not outlive its test.
pub struct Running(pub Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct Service {
    _process: Running,
    pub port: String,
    log: Arc<Mutex<String>>,
}

impl Service {
    /// The first address in the log is the one that counts.
    pub fn start(mut command: Command) -> Self {
        let process = command.stdout(Stdio::null()).stderr(Stdio::piped()).spawn();
        let mut process = Running(process.unwrap());
        let log = BufReader::new(process.0.stderr.take().unwrap());
        let (send, port) = mpsc::channel();
        let said = Arc::new(Mutex::new(String::new()));
        let so_far = said.clone();
        std::thread::spawn(move || {
            // To the end, or the agent could not write any more.
            for line in log.lines().map_while(Result::ok) {
                if let (true, Some((_, addr))) =
                    (line.contains(" listening"), line.split_once("addr="))
                {
                    let addr = addr.split_whitespace().next().unwrap();
                    let port = addr.rsplit(':').next().unwrap();
                    let _ = send.send(Ok(port.to_owned()));
                }
                *said.lock().unwrap() += &(line + "\n");
            }
            let _ = send.send(Err(said.lock().unwrap().clone()));
        });
        let port = port.recv_timeout(Duration::from_secs(60));
        Self {
            _process: process,
            port: port.expect("the service says nothing").unwrap(),
            log: so_far,
        }
    }

    /// The ID of its process.
    pub fn id(&self) -> u32 {
        self._process.0.id()
    }

    pub fn has_ended(&mut self) -> bool {
        self._process.0.try_wait().unwrap().is_some()
    }

    /// Whether this is in its log by now.
    pub fn has_said(&self, expected: &str) -> bool {
        self.log.lock().unwrap().contains(expected)
    }
}

/// The commands that a text shows, each on a line of its own.
pub fn commands(text: &str) -> Vec<&str> {
    let lines = text.lines().filter_map(|line| line.strip_prefix("  "));
    lines
        .filter(|line| line.starts_with("netanvil-cli ") || line.starts_with("curl "))
        .collect()
}

/// A line with other values than it shows.
pub fn with(line: &str, others: &[(&str, &str)]) -> String {
    others.iter().fold(line.into(), |line, (shown, used)| {
        assert!(line.contains(shown), "no {shown} in {line}");
        line.replace(shown, used)
    })
}

/// The commands below a heading of README.md, up to the next one.
pub fn in_the_readme(heading: &str) -> Vec<String> {
    let readme = include_str!("../../../../README.md");
    let (_, section) = readme.split_once(&format!("\n### {heading}\n")).unwrap();
    commands_of_blocks(section.split("\n### ").next().unwrap())
}

/// The commands in the blocks of a text, each in one line.
pub fn commands_of_blocks(markdown: &str) -> Vec<String> {
    let blocks = markdown.split("```sh\n").skip(1);
    let blocks = blocks.map(|block| block.split("```").next().unwrap());
    let text = blocks.collect::<String>().replace("\\\n", "");
    let commands = text.lines().filter(|line| !line.starts_with('#'));
    commands.map(String::from).collect()
}

/// Try something again until it is so, as what runs only looks at its files now and then.
pub fn soon(what: &str, mut is_so: impl FnMut() -> bool) {
    // Much longer than it takes.
    let end = Instant::now() + Duration::from_secs(120);
    while !is_so() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The part of a message that begins with this command, up to the end of its line.
pub fn command_in<'a>(said: &'a str, command: &str) -> &'a str {
    let start = said
        .find(command)
        .unwrap_or_else(|| panic!("no {command} in {said}"));
    said[start..].lines().next().unwrap()
}

/// The commands in the comments of an example, each in one line.
pub fn commands_of_comments(example: &str) -> Vec<String> {
    let comments = example.lines().filter_map(|line| line.strip_prefix("#   "));
    let text = comments.map(|line| line.to_owned() + "\n");
    let text = text.collect::<String>().replace("\\\n", "");
    text.lines().map(String::from).collect()
}

/// What an example has for this key, wherever that is.
pub fn values<'a>(example: &'a str, key: &str) -> Vec<&'a str> {
    let lines = example.lines().map(str::trim_start);
    let values = lines.filter_map(|line| line.strip_prefix(key)?.strip_prefix(": "));
    values.collect()
}

/// A new terminal: the side of the person and that of the program.
pub fn terminal() -> (File, OwnedFd) {
    use std::ptr::{null, null_mut};
    let (mut person, mut program) = (0, 0);
    // SAFETY: both numbers can be written to, and the rest may be missing.
    let result = unsafe { libc::openpty(&mut person, &mut program, null_mut(), null(), null()) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    // A program with this side would still wait when the person has gone.
    // SAFETY: it is open.
    let result = unsafe { libc::fcntl(person, libc::F_SETFD, libc::FD_CLOEXEC) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: they were just opened, and nobody else has them.
    unsafe { (File::from_raw_fd(person), OwnedFd::from_raw_fd(program)) }
}

/// Whether `ssh-keygen` is there. It is not on every machine, but it must not go unnoticed if
/// it is missing everywhere.
pub fn has_openssh() -> bool {
    let there = Command::new("ssh-keygen").arg("-?").output().is_ok();
    assert!(there || std::env::var_os("CI").is_none(), "no ssh-keygen");
    there
}
