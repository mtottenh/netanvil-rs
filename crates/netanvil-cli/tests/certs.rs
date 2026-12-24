//! Runs the real binary: it makes certificates, and all services work with them.

mod clients;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use clients::https;
use netanvil_certs::Files;
use netanvil_serve::Kind;
use netanvil_test_servers::recording::{self, Recording};

const PROGRAM: &str = env!("CARGO_BIN_EXE_netanvil-cli");

/// Somebody with a home directory of their own, where all commands are run.
struct User {
    home: tempfile::TempDir,
}

impl User {
    fn new() -> Self {
        // The program shows commands with this path.
        let home = tempfile::Builder::new().prefix("it's a home ").tempdir();
        let home = home.unwrap();
        // Or else it would use that of this machine.
        let dir = home.path().join(".config/netanvil");
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700).create(dir).unwrap();
        Self { home }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
    }

    fn prepare(&self, mut command: Command) -> Command {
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
    fn command(&self, args: &str) -> Command {
        let mut command = Command::new(PROGRAM);
        command.args(args.split_whitespace());
        self.prepare(command)
    }

    /// A line as somebody would type it.
    fn shell(&self, line: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", &format!("exec {line}")]);
        self.prepare(command)
    }

    /// Run `netanvil-cli certs`. Returns its exit code, and what it says to
    /// stdout and to stderr.
    fn certs(&self, args: &str) -> (i32, String, String) {
        finish(&mut self.command(&format!("certs {args}")))
    }

    fn succeed(&self, args: &str) -> String {
        let (code, stdout, stderr) = self.certs(args);
        assert_eq!(code, 0, "{args}: {stderr}");
        stdout
    }

    /// Run what has to fail, and return its message.
    fn fail(&self, args: &str, expected: i32) -> String {
        let (code, stdout, stderr) = self.certs(args);
        assert_eq!((code, stdout.as_str()), (expected, ""), "{args}: {stderr}");
        stderr
    }

    /// A CA in the directory `foreign`, as somebody could have it who does not
    /// use this program.
    fn have_foreign_ca(&self, scope: &str) {
        let other = Self::new();
        other.succeed(&format!("init {scope} --certs made"));
        fs::create_dir(self.path("foreign")).unwrap();
        for name in ["ca.crt", "ca.key"] {
            let to = self.path("foreign").join(name);
            fs::copy(other.path("made/ca").join(name), to).unwrap();
        }
    }

    /// All files and directories with their mode and content.
    fn contents(&self) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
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

fn finish(command: &mut Command) -> (i32, String, String) {
    let output = command.output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    let code = output.status.code().expect("no signal");
    (code, text(output.stdout), text(output.stderr))
}

/// A process that does not outlive its test.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Service {
    _process: Running,
    port: String,
}

impl Service {
    /// The first address in the log is the one that counts.
    fn start(mut command: Command) -> Self {
        let process = command.stdout(Stdio::null()).stderr(Stdio::piped()).spawn();
        let mut process = Running(process.unwrap());
        let log = BufReader::new(process.0.stderr.take().unwrap());
        let (send, port) = mpsc::channel();
        std::thread::spawn(move || {
            let mut said = String::new();
            // To the end, or the agent could not write any more.
            for line in log.lines().map_while(Result::ok) {
                if let (true, Some((_, addr))) =
                    (line.contains(" listening"), line.split_once("addr="))
                {
                    let addr = addr.split_whitespace().next().unwrap();
                    let port = addr.rsplit(':').next().unwrap();
                    let _ = send.send(Ok(port.to_owned()));
                }
                said += &(line + "\n");
            }
            let _ = send.send(Err(said));
        });
        let port = port.recv_timeout(Duration::from_secs(60));
        Self {
            _process: process,
            port: port.expect("the service says nothing").unwrap(),
        }
    }
}

/// The options for files that are not called as usual.
fn options(dir: &str, name: &str) -> String {
    format!("--tls-ca {dir}/ca.crt --tls-cert {dir}/{name}.crt --tls-key {dir}/{name}.key")
}

/// An agent with these certificates.
fn agent(user: &User, certificates: &str) -> Service {
    let args = format!("agent --listen 127.0.0.1:0 --cores 1 {certificates}");
    Service::start(user.command(&args))
}

/// Run a test with these certificates. Returns its exit code and what it says to
/// stderr.
fn leader(user: &User, certificates: &str, agent: &Service, target: &Recording) -> (i32, String) {
    let args = format!(
        "leader --workers localhost:{} --url http://{}/ --rps 50 --duration 1s {certificates}",
        agent.port, target.addr,
    );
    let (code, _, stderr) = finish(&mut user.command(&args));
    (code, stderr)
}

/// The commands that a text shows, each on a line of its own.
fn commands(text: &str) -> Vec<&str> {
    let lines = text.lines().filter_map(|line| line.strip_prefix("  "));
    lines
        .filter(|line| line.starts_with("netanvil-cli ") || line.starts_with("curl "))
        .collect()
}

/// A line with other values than it shows.
fn with(line: &str, others: &[(&str, &str)]) -> String {
    others.iter().fold(line.into(), |line, (shown, used)| {
        assert!(line.contains(shown), "no {shown} in {line}");
        line.replace(shown, used)
    })
}

#[test]
fn a_try_out_works_as_it_says() {
    let user = User::new();
    let said = user.succeed("init");
    let [run_agent, run_leader, run_test, ask] = commands(&said)[..] else {
        panic!("{said}");
    };
    let line = with(run_agent, &[("127.0.0.1:9090", "127.0.0.1:0")]);
    let agent = Service::start(user.shell(&(line + " --cores 1")));
    let target = recording::http();
    let url = format!("http://{}/", target.addr);
    let line = with(
        run_leader,
        &[
            ("localhost:9090", &format!("localhost:{}", agent.port)),
            ("http://localhost:8080", &url),
            ("--duration 10s", "--duration 1s"),
        ],
    );
    let (code, _, stderr) = finish(&mut user.shell(&line));
    assert_eq!(code, 0, "{stderr}");
    assert!(!target.requests().is_empty());

    let line = with(
        run_test,
        &[
            ("--api-port 8081", "--api-port 0"),
            ("http://localhost:8080", &url),
            ("--duration 10s", "--duration 60s"),
        ],
    );
    let test = Service::start(user.shell(&(line + " --cores 1")));
    let line = with(
        ask,
        &[("localhost:8081", &format!("localhost:{}", test.port))],
    );
    let (code, stdout, stderr) = finish(&mut user.shell(&(line + " --fail --silent --show-error")));
    assert_eq!(code, 0, "{stderr}");
    let status: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert!(status["state"].is_string(), "{status}");
    // Four for this machine, and the CA.
    assert_eq!(user.succeed("list").lines().count(), 5);
}

/// Each machine makes its own key, and somebody carries requests and
/// certificates around.
#[test]
fn a_cluster_works_with_signed_requests() {
    let [admin, agent_machine, leader_machine] = [User::new(), User::new(), User::new()];
    let carry = |from: PathBuf, to: PathBuf| assert!(fs::copy(from, to).unwrap() > 0);

    let said = admin.succeed("init --cluster --certs cluster");
    let shown = commands(&said).join("\n");
    assert_eq!(
        shown,
        "netanvil-cli certs request ADDRESS...\n\
         netanvil-cli certs request --as leader\n\
         netanvil-cli certs request --as server ADDRESS...\n\
         netanvil-cli certs request --as operator\n\
         netanvil-cli certs sign NAME.csr --as agent --name NAME --certs cluster\n\
         netanvil-cli certs sign NAME.csr --as server --name NAME --certs cluster\n\
         netanvil-cli certs sign NAME.csr --as leader --name NAME --certs cluster\n\
         netanvil-cli certs sign NAME.csr --as operator --name NAME --certs cluster"
    );
    for (machine, request, kind, name, sign) in [
        (
            &agent_machine,
            "request agent.example localhost",
            "agent",
            "agent.example",
            "netanvil-cli certs sign agent.example.csr --as agent",
        ),
        (
            &leader_machine,
            "request --as leader",
            "leader",
            "leader1",
            "netanvil-cli certs sign NAME.csr --as leader --name NAME",
        ),
    ] {
        let said = machine.succeed(&format!("{request} --certs certs"));
        let key = said.lines().find(|line| line.contains("sha256:")).unwrap();
        assert_eq!(commands(&said)[0], sign);
        carry(
            machine.path(&format!("certs/{kind}.csr")),
            admin.path(&format!("{name}.csr")),
        );
        let sign = sign.replace("NAME", name) + " --yes --certs cluster";
        let (code, stdout, stderr) = finish(&mut admin.shell(&sign));
        assert_eq!(code, 0, "{stderr}");
        assert!(stderr.contains(key.trim()), "{stderr}");
        assert!(stdout.contains(&format!("as {kind}.crt")), "{stdout}");
        carry(
            admin.path(&format!("{name}.crt")),
            machine.path(&format!("certs/{kind}.crt")),
        );
        carry(admin.path("cluster/ca.crt"), machine.path("certs/ca.crt"));
    }
    let list = admin.succeed("list --certs cluster");
    let lines: Vec<_> = list.lines().collect();
    assert_eq!(lines.len(), 3, "{list}");
    assert!(
        lines[0].starts_with("agent   agent.example  until "),
        "{list}"
    );
    assert!(lines[0].ends_with("  agent.example, localhost"), "{list}");
    assert!(
        lines[1].starts_with("leader  leader1        until "),
        "{list}"
    );

    // Before it ends, the leader gets another one in the same way.
    carry(admin.path("leader1.csr"), admin.path("leader1-2.csr"));
    let sign = "sign leader1-2.csr --as leader --name leader1 --yes --certs cluster";
    let (code, _, stderr) = admin.certs(sign);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stderr.contains("The leader leader1 already has:"),
        "{stderr}"
    );
    assert!(stderr.contains("for the same key"), "{stderr}");
    let next = leader_machine.path("certs/leader.crt");
    assert_ne!(
        fs::read(admin.path("leader1-2.crt")).unwrap(),
        fs::read(&next).unwrap()
    );
    carry(admin.path("leader1-2.crt"), next);

    let running = agent(&agent_machine, "--certs certs");
    let target = recording::http();
    let (code, stderr) = leader(&leader_machine, "--certs certs", &running, &target);
    assert_eq!(code, 0, "{stderr}");
    assert!(!target.requests().is_empty());
}

/// Its agents keep what they have. As certificates of clients, those are of no use
/// any more, and nor are those that leaders had.
#[test]
fn a_cluster_with_older_certificates_goes_on() {
    let user = User::new();
    let script = "/../netanvil-certs/tests/old-certs.sh";
    let script = format!("{}{script}", env!("CARGO_MANIFEST_DIR"));
    let made = Command::new(script).arg(user.path("old")).output().unwrap();
    assert!(made.status.success(), "{made:?}");
    let said = user.succeed("init --ca old --certs new");
    assert!(said.contains("old is not needed any more"), "{said}");
    let about_old_ones = "Leaders need new ones";
    assert!(said.contains(about_old_ones), "{said}");
    let said = user.succeed("init --cluster --certs other");
    assert!(!said.contains(about_old_ones), "{said}");
    user.succeed("request localhost --certs new");
    user.succeed("request --as leader --certs new");
    user.succeed("sign new/agent.csr --as agent --yes --certs new");
    user.succeed("sign new/leader.csr --as leader --name a --yes --certs new");

    let target = recording::http();
    let (old, new) = (options("old", "agent"), "--certs new");
    for (certificates, warnings) in [(old.as_str(), 1), (new, 0)] {
        let agent = agent(&user, certificates);
        let before = target.requests().len();
        let (code, stderr) = leader(&user, new, &agent, &target);
        assert_eq!(code, 0, "{stderr}");
        assert!(target.requests().len() > before);
        // However often the leader has connected.
        let warning = "the certificate of localhost only says that it is for this address";
        assert_eq!(stderr.matches(warning).count(), warnings, "{stderr}");

        let before = target.requests().len();
        let reason = "the certificate does not say who has it";
        for name in ["agent", "leader"] {
            let (code, stderr) = leader(&user, &options("old", name), &agent, &target);
            assert_eq!(code, 2, "{stderr}");
            assert!(stderr.contains(reason), "{stderr}");
        }
        // Nor with a program that does not look at it.
        let file = |name: &str| user.path("old").join(name);
        let client = https(&Files {
            trusted: file("ca.crt"),
            certificate: file("agent.crt"),
            key: file("agent.key"),
        });
        for path in ["/info", "/metrics", "/stop"] {
            let url = format!("https://localhost:{}{path}", agent.port);
            let answer = match path {
                "/stop" => client.post(url).send(),
                _ => client.get(url).send(),
            };
            let answer = answer.unwrap();
            assert_eq!(answer.status().as_u16(), 403, "{path}");
            assert!(answer.text().unwrap().contains(reason), "{path}");
        }
        assert_eq!(target.requests().len(), before);
    }
}

/// Whoever goes on with one for a single machine is told that it stays one.
#[test]
fn a_ca_that_is_taken_over_keeps_its_limits() {
    for (scope, is_limited) in [("", true), ("--cluster", false)] {
        let user = User::new();
        user.have_foreign_ca(scope);
        let said = user.succeed("init --ca foreign --certs adopted");
        let limits = said.contains("only good for servers on this machine");
        assert_eq!(limits, is_limited, "{said}");
        user.succeed("request agent.example --certs agent");
        let sign = "sign agent/agent.csr --as agent --yes --certs adopted";
        let (code, _, stderr) = user.certs(sign);
        assert_eq!(code != 0, is_limited, "{stderr}");
    }
}

#[test]
fn files_are_private_whatever_the_umask_is() {
    for umask in [0, 0o022, 0o777] {
        let user = User::new();
        user.have_foreign_ca("--cluster");
        let first = user.contents();
        let mut before = first.clone();
        for args in [
            "init",
            "init --certs a/b/try-out",
            "init --cluster --certs cluster",
            "request agent.example --certs c/agent",
            "request --as leader --certs leader",
            "sign c/agent/agent.csr --as agent --yes --certs cluster",
            "sign leader/leader.csr --as leader --name a --yes --certs cluster",
            "init --ca foreign --certs adopted",
        ] {
            let mut command = user.command(&format!("certs {args}"));
            // SAFETY: it only calls a function that is safe after a fork.
            unsafe {
                command.pre_exec(move || {
                    libc::umask(umask);
                    Ok(())
                })
            };
            let (code, _, stderr) = finish(&mut command);
            assert_eq!(code, 0, "{args}: {stderr}");
            let after = user.contents();
            assert!(after.len() > before.len(), "{args}");
            for (path, (mode, content)) in &after {
                if first.contains_key(path) {
                    continue;
                }
                let expected = if path.is_dir() { 0o700 } else { 0o600 };
                assert_eq!(*mode, expected, "{path:?} with umask {umask:o}");
                let is_key = path.extension().is_some_and(|name| name == "key");
                let has_key = String::from_utf8_lossy(content).contains("PRIVATE KEY");
                assert_eq!(is_key, has_key, "{path:?}");
            }
            before = after;
        }
    }
}

#[test]
fn nothing_is_replaced() {
    let user = User::new();
    user.have_foreign_ca("--cluster");
    for args in [
        "init",
        "init --cluster --certs cluster",
        "init --ca foreign --certs adopted",
        "request agent.example --certs agent",
        "request --as leader --certs leader",
        "sign agent/agent.csr --as agent --yes --certs cluster",
    ] {
        user.succeed(args);
        let before = user.contents();
        let error = user.fail(args, 1);
        assert!(error.contains("exists already"), "{error}");
        assert_eq!(user.contents(), before, "{args}");
    }
    // Not even by a CA of another kind.
    let before = user.contents();
    for args in ["init --cluster", "init --ca foreign"] {
        let error = user.fail(args, 1);
        assert!(error.contains("--certs with another directory"), "{error}");
    }
    assert_eq!(user.contents(), before);
}

/// Nobody could answer the question.
#[test]
fn without_a_terminal_signing_needs_yes() {
    let user = User::new();
    user.succeed("init --cluster --certs cluster");
    user.succeed("request agent.example --certs agent");
    let before = user.contents();
    let sign = "sign agent/agent.csr --as agent --certs cluster";
    let error = user.fail(sign, 1);
    assert!(error.contains("--yes"), "{error}");
    // This is how to see what it would say.
    assert!(error.contains("Certificate for the agent agent.example"));

    // An answer that nobody has typed is none, and nor is one to a question that
    // nobody has seen.
    for is_typed in [false, true] {
        let (mut person, side) = terminal();
        let mut command = user.command(&format!("certs {sign}"));
        match is_typed {
            true => command.stdin(side).stderr(Stdio::null()),
            false => command.stdin(Stdio::piped()).stderr(side),
        };
        let mut process = Running(command.spawn().unwrap());
        let answered = match process.0.stdin.take() {
            Some(mut pipe) => pipe.write_all(b"y\n"),
            None => person.write_all(b"y\n"),
        };
        let status = process.0.wait().unwrap();
        // It may have ended before the answer.
        assert_eq!(status.code(), Some(1), "{is_typed}: {status}, {answered:?}");
        assert_eq!(user.contents(), before);
    }

    user.succeed(&format!("{sign} --yes"));
    assert_eq!(user.succeed("list --certs cluster").lines().count(), 2);
}

/// A new terminal: the side of the person and that of the program.
fn terminal() -> (File, OwnedFd) {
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

#[test]
fn only_a_clear_yes_signs() {
    let user = User::new();
    user.succeed("init --cluster --certs cluster");
    let said = user.succeed("request agent.example 10.0.0.2 --certs agent");
    let key = said.lines().find(|line| line.contains("sha256:")).unwrap();
    let mut signed = 0;
    // The last one is Ctrl+D.
    for (i, (typed, is_yes)) in [
        ("\n", false),
        ("n\n", false),
        ("sure\n", false),
        ("yy\n", false),
        ("\u{4}", false),
        ("y\n", true),
        ("Yes\n", true),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("{i}.csr");
        fs::copy(user.path("agent/agent.csr"), user.path(&name)).unwrap();
        let (mut person, program) = terminal();
        let args = format!("certs sign {name} --as agent --name node1 --for 12h --certs cluster");
        let mut command = user.command(&args);
        command.stdin(program.try_clone().unwrap()).stderr(program);
        let process = command.stdout(Stdio::null()).spawn().unwrap();
        let mut process = Running(process);
        // It has the terminal open as well, and would keep it if the program
        // ends early.
        drop(command);
        let mut question = String::new();
        let mut byte = [0];
        while !question.ends_with("Sign it? [y/N] ") {
            assert_eq!(person.read(&mut byte).unwrap(), 1, "{question}");
            question.push(byte[0].into());
        }
        for expected in ["agent node1", "agent.example, 10.0.0.2", key.trim()] {
            assert!(question.contains(expected), "{question}");
        }
        person.write_all(typed.as_bytes()).unwrap();
        let status = process.0.wait().unwrap();
        assert_eq!(status.success(), is_yes, "{typed:?}: {status}");
        assert_eq!(user.path(&format!("{i}.crt")).exists(), is_yes);
        signed += usize::from(is_yes);
        let list = user.succeed("list --certs cluster");
        assert_eq!(list.lines().count(), signed + 1, "{typed:?}: {list}");
    }
}

/// No service would accept the others.
#[test]
fn only_those_whom_services_know_get_certificates() {
    use Kind::*;
    let user = User::new();
    user.succeed("init --cluster --certs cluster");
    let before = user.contents();
    for kind in Kind::ALL {
        let is_known = !matches!(kind, Viewer | Submitter);
        let (address, name) = match kind {
            Agent | Server => ("a.example", ""),
            _ => ("", "--name a"),
        };
        for args in [
            format!("request {address} --as {kind} --certs {kind}"),
            format!("sign {kind}/{kind}.csr --as {kind} {name} --yes --certs cluster"),
        ] {
            if is_known {
                user.succeed(&args);
                continue;
            }
            let error = user.fail(&args, 2);
            let known = "agent, server, leader, operator, signal, metrics";
            assert!(error.contains(known), "{error}");
        }
        assert_eq!(user.path(kind.as_str()).exists(), is_known, "{kind}");
    }
    assert!(user.contents().len() > before.len());
    user.succeed("init");
    for kind in Kind::ALL {
        let made = user.path(&format!(".config/netanvil/{kind}.crt")).exists();
        let is_needed = matches!(kind, Agent | Server | Leader | Operator);
        assert_eq!(made, is_needed, "{kind}");
    }
}

#[test]
fn a_mistake_changes_nothing() {
    let user = User::new();
    user.succeed("init --certs try-out");
    user.succeed("init --cluster --certs cluster");
    user.succeed("request agent.example --certs agent");
    user.succeed("request --as leader --certs leader");
    fs::copy(user.path("agent/agent.csr"), user.path("bad.csr")).unwrap();
    let mut bad = fs::read_to_string(user.path("bad.csr")).unwrap();
    let last = bad.rfind("\n-----END").unwrap() - 8;
    bad.replace_range(
        last..last + 1,
        if &bad[last..last + 1] == "A" {
            "B"
        } else {
            "A"
        },
    );
    fs::write(user.path("bad.csr"), bad).unwrap();
    let before = user.contents();
    for (args, code, expected) in [
        (
            "init --cluster --ca cluster/ca --certs new",
            2,
            "cannot be used with",
        ),
        ("init --ca nowhere --certs new", 1, "nowhere"),
        (
            "init --ca cluster/ca --certs new",
            1,
            "copy the whole directory",
        ),
        ("request --certs new", 1, "certs request ADDRESS..."),
        ("request agent:9090 --certs new", 2, "without a port"),
        (
            "request --as leader a.example --certs new",
            1,
            "has no address",
        ),
        ("sign agent/agent.csr --certs cluster --yes", 2, "--as"),
        (
            "sign leader/leader.csr --as leader --certs cluster --yes",
            2,
            "--name",
        ),
        (
            "sign leader/leader.csr --as agent --certs cluster --yes",
            1,
            "certs request",
        ),
        (
            "sign agent/agent.csr --as leader --name a --certs cluster --yes",
            1,
            "agent.example",
        ),
        (
            "sign agent/agent.csr --as agent --name Ann --certs cluster --yes",
            2,
            "a-z",
        ),
        (
            "sign agent/agent.csr --as agent --for 366d --certs cluster --yes",
            1,
            "365 days",
        ),
        (
            "sign leader/leader.csr --as leader --name a --for 91d --certs cluster --yes",
            1,
            "90",
        ),
        (
            "sign agent/agent.csr --as agent --for 1y --certs cluster --yes",
            2,
            "30d",
        ),
        (
            "sign agent/agent.csr --as agent --certs try-out --yes",
            1,
            "init --cluster",
        ),
        (
            "sign bad.csr --as agent --certs cluster --yes",
            1,
            "signature",
        ),
        (
            "sign agent/agent.key --as agent --certs cluster --yes",
            1,
            "no certificate request",
        ),
        (
            "sign nothing.csr --as agent --certs cluster --yes",
            1,
            "nothing.csr",
        ),
        ("sign agent/agent.csr --as agent --yes", 1, "certs init"),
        ("list --certs agent", 1, "no CA in agent"),
        ("list --certs nowhere", 1, "no CA in nowhere"),
    ] {
        let error = user.fail(args, code);
        assert!(error.contains(expected), "{args}: {error}");
        assert!(!error.contains("PRIVATE KEY"), "{args}");
        assert_eq!(user.contents(), before, "{args}");
    }
}

/// A key without its request would be in the way of the next attempt.
#[test]
fn a_request_that_cannot_be_written_leaves_no_key() {
    let user = User::new();
    let before = user.contents();
    let names: String = (0..60).map(|i| format!(" agent{i}.example")).collect();
    let mut command = user.command(&format!("certs request{names}"));
    // SAFETY: it only calls functions that are safe after a fork.
    unsafe {
        command.pre_exec(|| {
            // More than a key has, and less than this request.
            let limit = libc::rlimit {
                rlim_cur: 1024,
                rlim_max: 1024,
            };
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            match libc::setrlimit(libc::RLIMIT_FSIZE, &limit) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        })
    };
    let (code, _, stderr) = finish(&mut command);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("agent.csr"), "{stderr}");
    assert_eq!(user.contents(), before);
    user.succeed(&format!("request{names}"));
}

/// Then it needs one when it is signed, or `sign` would fail.
#[test]
fn an_agent_whose_address_is_no_name_gets_one() {
    let user = User::new();
    for address in ["fd00::1", "*.agents.example"] {
        let dir = address.replace(['*', ':'], "x");
        let said = user.succeed(&format!("request {address} agent.example --certs {dir}"));
        let sign = "netanvil-cli certs sign NAME.csr --as agent --name NAME";
        assert_eq!(commands(&said)[0], sign, "{said}");
        assert!(said.contains("with a name for this agent"), "{said}");
    }
}

#[test]
fn a_directory_is_named_or_usual() {
    let user = User::new();
    let init = |variable: Option<&str>, args: &str| {
        let mut command = user.command(&format!("certs init {args}"));
        command.envs(variable.map(|dir| ("NETANVIL_CERTS", dir)));
        finish(&mut command)
    };
    for (variable, args, dir) in [
        (None, "", ".config/netanvil"),
        (Some("variable"), "", "variable"),
        (Some("another"), "--certs option", "option"),
    ] {
        let (code, _, stderr) = init(variable, args);
        assert_eq!(code, 0, "{stderr}");
        assert!(user.path(dir).join("ca/ca.key").exists());
    }
    assert!(!user.path("another").exists());
    // Set, but to nothing.
    let (code, _, stderr) = init(Some(""), "");
    assert_eq!(code, 1);
    assert!(stderr.contains("NETANVIL_CERTS"), "{stderr}");
}
