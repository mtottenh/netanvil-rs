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
use std::time::{Duration, SystemTime};

use clients::https;
use netanvil_certs::{Ca, Files, Places, Scope};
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
    // Four are for this machine, and its CA has signed them.
    let list = user.succeed("list");
    for kind in ["agent", "server", "leader", "operator"] {
        let line = format!("  {kind:<8}  localhost  until ");
        assert_eq!(list.matches(&line).count(), 2, "{list}");
    }
    assert_eq!(list.matches("Trusted CA, until ").count(), 1, "{list}");
    assert_eq!(list.lines().count(), 11, "{list}");
}

/// The commands below a heading of README.md, up to the next one.
fn in_the_readme(heading: &str) -> Vec<String> {
    let readme = include_str!("../../../README.md");
    let (_, section) = readme.split_once(&format!("\n### {heading}\n")).unwrap();
    commands_of_blocks(section.split("\n### ").next().unwrap())
}

/// The commands in the blocks of a text, each in one line.
fn commands_of_blocks(markdown: &str) -> Vec<String> {
    let blocks = markdown.split("```sh\n").skip(1);
    let blocks = blocks.map(|block| block.split("```").next().unwrap());
    let text = blocks.collect::<String>().replace("\\\n", "");
    let commands = text.lines().filter(|line| !line.starts_with('#'));
    commands.map(String::from).collect()
}

/// For somebody who has never used this program.
#[test]
fn the_first_steps_lead_to_a_leader_with_two_agents() {
    let steps = in_the_readme("Trying it on one machine");
    let docs = include_str!("../../../docs/README.md");
    assert_eq!(commands_of_blocks(docs), steps);
    let [init, first, second, leader] = &steps[..] else {
        panic!("{steps:?}");
    };
    let user = User::new();
    let (code, _, stderr) = finish(&mut user.shell(init));
    assert_eq!(code, 0, "{stderr}");
    let agents = [(first, "9091"), (second, "9092")].map(|(line, port)| {
        let line = with(line, &[(&format!("127.0.0.1:{port}"), "127.0.0.1:0")]);
        (Service::start(user.shell(&line)), port)
    });
    let target = recording::http();
    let mut line = with(
        leader,
        &[
            ("http://localhost:8080", &format!("http://{}/", target.addr)),
            ("--duration 10s", "--duration 1s"),
        ],
    );
    for (agent, port) in &agents {
        let used = format!("localhost:{}", agent.port);
        line = with(&line, &[(&format!("localhost:{port}"), &used)]);
    }
    let (code, stdout, stderr) = finish(&mut user.shell(&line));
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("Nodes:          2\n"), "{stdout}");
    assert!(!target.requests().is_empty());
}

/// The last part of the guide to a first plugin, for somebody without certificates.
#[test]
fn the_first_plugin_runs_on_an_agent_as_the_guide_says() {
    let guide = include_str!("../../../docs/plugins.md");
    let (_, section) = guide.split_once("\nTo run it on [agents]").unwrap();
    let (section, _) = section.split_once("\n### ").unwrap();
    let steps = commands_of_blocks(section);
    let [init, agent, leader] = &steps[..] else {
        panic!("{steps:?}");
    };
    let user = User::new();
    let shop = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/lua-plugin/shop.lua"
    );
    fs::copy(shop, user.path("shop.lua")).unwrap();
    let (code, _, stderr) = finish(&mut user.shell(init));
    assert_eq!(code, 0, "{stderr}");
    let line = with(agent, &[("127.0.0.1:9090", "127.0.0.1:0")]);
    let agent = Service::start(user.shell(&line));
    let target = recording::http();
    let line = with(
        leader,
        &[
            ("127.0.0.1:9090", &format!("127.0.0.1:{}", agent.port)),
            ("127.0.0.1:8000", &target.addr.to_string()),
        ],
    );
    let (code, _, stderr) = finish(&mut user.shell(&line));
    assert_eq!(code, 0, "{stderr}");
    assert!(!target.requests().is_empty());
}

/// From several machines without anything to a test on them.
#[test]
fn a_cluster_comes_about_as_the_readme_says() {
    let steps = in_the_readme("Certificates for a cluster");
    let [init, request, request_as_leader, sign, sign_other, sign_leader, install] = &steps[..]
    else {
        panic!("{steps:?}");
    };
    let run = |user: &User, line: &str| {
        let (code, _, stderr) = finish(&mut user.shell(line));
        assert_eq!(code, 0, "{line}: {stderr}");
    };
    let admin = User::new();
    run(&admin, init);
    // An address in the file stands for one that this machine has.
    let [agent, other, leader] = [
        ("agent", "10.0.0.2", "127.0.0.2", request, sign),
        ("agent", "10.0.0.3", "127.0.0.3", request, sign_other),
        (
            "leader",
            "leader1",
            "leader1",
            request_as_leader,
            sign_leader,
        ),
    ]
    .map(|(kind, shown, name, request, sign)| {
        let machine = User::new();
        run(&machine, &request.replace("10.0.0.2", name));
        let request = machine.path(&format!(".config/netanvil/{kind}.csr"));
        fs::copy(request, admin.path(&format!("{name}.csr"))).unwrap();
        run(&admin, &(with(sign, &[(shown, name)]) + " --yes"));
        let certificate = format!("{name}.crt");
        fs::copy(admin.path(&certificate), machine.path(&certificate)).unwrap();
        let ca = admin.path(".config/netanvil/ca.crt");
        fs::copy(ca, machine.path("ca.crt")).unwrap();
        run(&machine, &(with(install, &[("10.0.0.2", name)]) + " --yes"));
        machine
    });

    let run_agent = in_the_readme("Running agents");
    let agents = [(&agent, "127.0.0.2"), (&other, "127.0.0.3")].map(|(machine, address)| {
        // They have the same host name here.
        let here = format!("--listen {address}:0 --node-id {address} --cores 1");
        let line = with(&run_agent[0], &[("--listen 9090", &here)]);
        Service::start(machine.shell(&line))
    });
    let run_leader = in_the_readme("Running a one-shot test from the leader");
    let target = recording::http();
    let line = with(
        &run_leader[0],
        &[
            ("10.0.0.2:9090", &format!("127.0.0.2:{}", agents[0].port)),
            ("10.0.0.3:9090", &format!("127.0.0.3:{}", agents[1].port)),
            (
                "https://target.example.com",
                &format!("http://{}/", target.addr),
            ),
            ("--rps 5000", "--rps 100"),
            ("--duration 60s", "--duration 1s"),
        ],
    );
    let (code, stdout, stderr) = finish(&mut leader.shell(&line));
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("Nodes:          2\n"), "{stdout}");
    assert!(!target.requests().is_empty());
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
         netanvil-cli certs sign NAME.csr --as operator --name NAME --certs cluster\n\
         netanvil-cli certs install NAME.crt ca.crt"
    );
    let ca = said.lines().find(|line| line.contains("sha256:"));
    let ca = ca.unwrap().trim();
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
        let [shown, install] = commands(&said)[..] else {
            panic!("{said}");
        };
        assert_eq!(shown, sign);
        carry(
            machine.path(&format!("certs/{kind}.csr")),
            admin.path(&format!("{name}.csr")),
        );
        let sign = sign.replace("NAME", name) + " --yes --certs cluster";
        let (code, stdout, stderr) = finish(&mut admin.shell(&sign));
        assert_eq!(code, 0, "{stderr}");
        assert!(stderr.contains(key.trim()), "{stderr}");
        assert!(stdout.contains(ca), "{stdout}");
        let install = install.replace("NAME", name);
        assert_eq!(format!("{} --certs certs", commands(&stdout)[0]), install);

        carry(
            admin.path(&format!("{name}.crt")),
            machine.path(&format!("{name}.crt")),
        );
        carry(admin.path("cluster/ca.crt"), machine.path("ca.crt"));
        let (code, stdout, stderr) = finish(&mut machine.shell(&(install + " --yes")));
        assert_eq!(code, 0, "{stderr}");
        assert!(
            stderr.contains(key.trim()) && stderr.contains(ca),
            "{stderr}"
        );
        let service = format!("netanvil-cli {kind}");
        assert!(commands(&stdout)[0].starts_with(&service), "{stdout}");
        // Whoever compares them sees that it is the same one.
        assert!(machine.succeed("list --certs certs").contains(ca));
    }
    let list = admin.succeed("list --certs cluster");
    let lines: Vec<_> = list.lines().collect();
    assert_eq!(lines.len(), 4, "{list}");
    assert!(lines[0].contains(ca), "{list}");
    assert!(
        lines[2].starts_with("  agent   agent.example  until "),
        "{list}"
    );
    assert!(lines[2].ends_with("  agent.example, localhost"), "{list}");
    assert!(
        lines[3].starts_with("  leader  leader1        until "),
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
    let [new, used, old] = ["leader1-2.crt", "certs/leader.crt", "certs/leader.crt.old"]
        .map(|name| leader_machine.path(name));
    let last = fs::read(&used).unwrap();
    carry(admin.path("leader1-2.crt"), new.clone());
    // The machine knows the CA by now, so there is nothing to ask.
    leader_machine.succeed("install leader1-2.crt --certs certs");
    assert_eq!(fs::read(&used).unwrap(), fs::read(new).unwrap());
    assert_eq!(fs::read(old).unwrap(), last);

    let running = agent(&agent_machine, "--certs certs");
    let target = recording::http();
    let (code, stderr) = leader(&leader_machine, "--certs certs", &running, &target);
    assert_eq!(code, 0, "{stderr}");
    assert!(!target.requests().is_empty());
}

/// Certificates as they were made for older programs, in a directory of `user`.
fn old_certificates(user: &User, dir: &str) {
    let script = "/../netanvil-certs/tests/old-certs.sh";
    let script = format!("{}{script}", env!("CARGO_MANIFEST_DIR"));
    let made = Command::new(script).arg(user.path(dir)).output().unwrap();
    assert!(made.status.success(), "{made:?}");
}

/// Its agents keep what they have. As certificates of clients, those are of no use
/// any more, and nor are those that leaders had.
#[test]
fn a_cluster_with_older_certificates_goes_on() {
    let user = User::new();
    old_certificates(&user, "old");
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
    // Nobody has to replace what goes on.
    let list = user.succeed("list --certs old");
    for (name, said) in [
        (
            "agent",
            "Leaders accept it for an agent, with a warning, until 2",
        ),
        (
            "leader",
            "so nobody accepts it. For one that does: netanvil-cli certs request",
        ),
    ] {
        let expected = format!("old/{name}.crt: this certificate does not say");
        let line = list.lines().find(|line| line.starts_with(&expected));
        assert!(line.is_some_and(|line| line.contains(said)), "{list}");
    }
}

/// Do all that `machine` was told to do for its next certificate: it goes to the CA of
/// `admin` and back. `name` is that of the owner, if nobody knows it yet.
fn follow(said: &str, machine: &User, admin: &User, cluster: &str, name: &str) {
    let said = said.replace("NAME", name);
    let (_, said) = said.split_once("Copy ").unwrap();
    let (request, copy) = said.split_once(" to the machine with the CA as ").unwrap();
    let copy = copy.split([',', ' ']).next().unwrap();
    fs::copy(machine.path(request), admin.path(copy)).unwrap();
    let [sign, install] = commands(said)[..] else {
        panic!("{said}");
    };
    let run = |user: &User, line: &str| {
        let (code, _, stderr) = finish(&mut user.shell(line));
        assert_eq!(code, 0, "{line}: {stderr}");
    };
    run(admin, &format!("{sign} --yes --certs {cluster}"));
    let certificate = copy.replace(".csr", ".crt");
    fs::copy(admin.path(&certificate), machine.path(&certificate)).unwrap();
    let ca = admin.path(&format!("{cluster}/ca.crt"));
    fs::copy(ca, machine.path("ca.crt")).unwrap();
    run(machine, &format!("{install} --yes"));
}

/// The part of a message that begins with this command, up to the end of its line.
fn command_in<'a>(said: &'a str, command: &str) -> &'a str {
    let start = said
        .find(command)
        .unwrap_or_else(|| panic!("no {command} in {said}"));
    said[start..].lines().next().unwrap()
}

/// Certificates end after a while, and whoever has made them by a single command does
/// not know another one.
#[test]
fn a_try_out_can_go_on_after_its_end() {
    let user = User::new();
    let kinds = [Kind::Agent, Kind::Server, Kind::Leader, Kind::Operator];
    let earlier = SystemTime::now() - Duration::from_secs(400 * 24 * 60 * 60);
    let places = Places::new(Some(user.path("my-certs"))).unwrap();
    let ca = Ca::new(Scope::ThisMachine, earlier).unwrap();
    let dir = places.for_new_files().unwrap();
    dir.init(&ca, &kinds, earlier).unwrap();

    let agent_args = "agent --listen 127.0.0.1:0 --cores 1 --certs my-certs";
    let (code, _, stderr) = finish(&mut user.command(agent_args));
    assert_ne!(code, 0);
    let renew = command_in(&stderr, "netanvil-cli certs renew");
    assert_eq!(renew, "netanvil-cli certs renew agent --certs my-certs");
    let again = "netanvil-cli certs renew agent server leader operator --certs my-certs";
    let list = user.succeed("list --certs my-certs");
    assert_eq!(command_in(&list, "netanvil-cli"), again);
    // This one is refused, but names the other.
    let refused = user.fail("init --certs my-certs", 1);
    assert_eq!(command_in(&refused, "netanvil-cli"), again);
    let (code, stdout, stderr) = finish(&mut user.shell(again));
    assert_eq!(code, 0, "{stderr}");
    for kind in kinds {
        let line = format!("Certificate for the {kind} localhost\n");
        assert!(stdout.contains(&line), "{stdout}");
    }
    let done = "What runs with an old certificate has to be started again.";
    let (_, left_to_do) = stdout.split_once(done).unwrap();
    let old: Vec<_> = kinds.map(|kind| dir.old_key(kind)).into();
    assert!(old.iter().all(|key| key.exists()));
    let remove = left_to_do.lines().last().unwrap();
    let (code, _, stderr) = finish(&mut user.shell(remove.trim()));
    assert_eq!(code, 0, "{stderr}");
    assert!(!old.iter().any(|key| key.exists()));

    let agent = agent(&user, "--certs my-certs");
    let target = recording::http();
    let (code, stderr) = leader(&user, "--certs my-certs", &agent, &target);
    assert_eq!(code, 0, "{stderr}");
    assert!(!target.requests().is_empty());
    let list = user.succeed("list --certs my-certs");
    assert!(!list.contains("certs renew"), "{list}");
    // Not longer than wanted, either.
    let said = user.succeed("renew leader --for 1h --certs my-certs");
    let (_, until) = said.split_once("valid until: ").unwrap();
    let day = |time| netanvil_certs::utc(time)[..10].to_owned();
    let hour = Duration::from_secs(60 * 60);
    let days = [SystemTime::now(), SystemTime::now() + hour].map(day);
    assert!(days.contains(&until[..10].into()), "{until}");
}

/// Two files that belong together get their names one after the other. Whoever is
/// interrupted between the two finds out what to do.
#[test]
fn half_a_change_can_be_finished() {
    let interrupted = |user: &User, dir: &str| {
        let name = |name: &str| user.path(&format!("{dir}/agent{name}"));
        fs::rename(name(".new.key"), name(".key")).unwrap();
        let agent = format!("agent --listen 127.0.0.1:0 --cores 1 --certs {dir}");
        let (code, _, stderr) = finish(&mut user.command(&agent));
        assert_ne!(code, 0);
        let said =
            "If 'netanvil-cli certs install' or 'certs renew' was interrupted, do that again";
        assert!(stderr.contains(said), "{stderr}");
    };
    // Where the CA is, this command does all of it.
    let user = User::new();
    user.succeed("init --certs certs");
    user.succeed("request localhost --certs certs");
    interrupted(&user, "certs");
    user.succeed("renew agent --certs certs");
    drop(agent(&user, "--certs certs"));

    let [admin, machine] = [User::new(), User::new()];
    admin.succeed("init --cluster --certs cluster");
    let said = machine.succeed("request localhost --certs certs");
    follow(&said, &machine, &admin, "cluster", "");
    let said = machine.succeed("renew agent --certs certs");
    interrupted(&machine, "certs");
    let refused = machine.fail("renew agent --certs certs", 1);
    assert!(
        refused.contains("was interrupted. Do that again"),
        "{refused}"
    );
    // The request is still there, so all of it can be done once more.
    follow(&said, &machine, &admin, "cluster", "");
    drop(agent(&machine, "--certs certs"));
    machine.succeed("renew agent --certs certs");
}

/// The leader uses one that is not in the certificate of the agent.
#[test]
fn an_agent_gets_one_more_address() {
    let [admin, machine] = [User::new(), User::new()];
    admin.succeed("init --cluster --certs cluster");
    admin.succeed("request --as leader --certs cluster");
    admin.succeed("sign cluster/leader.csr --as leader --name a --yes --certs cluster");
    let said = machine.succeed("request node1 127.0.0.2");
    follow(&said, &machine, &admin, "cluster", "");
    let start = || {
        let args = "agent --listen 127.0.0.3:0 --cores 1";
        Service::start(machine.command(args))
    };
    let target = recording::http();
    let leader = |agent: &Service| {
        let args = format!(
            "leader --workers 127.0.0.3:{} --url http://{}/ --rps 50 --duration 1s --certs cluster",
            agent.port, target.addr
        );
        finish(&mut admin.command(&args))
    };
    let agent = start();
    let (code, _, stderr) = leader(&agent);
    assert_ne!(code, 0);
    let error = stderr.lines().last().unwrap();
    let request = command_in(error, "netanvil-cli certs request");
    assert_eq!(
        request,
        "netanvil-cli certs request node1 127.0.0.2 127.0.0.3 --as agent"
    );
    let (code, said, stderr) = finish(&mut machine.shell(request));
    assert_eq!(code, 0, "{stderr}");
    // It is the same agent, and goes on in the meantime.
    assert!(said.contains(".csr --as agent\n"), "{said}");
    drop(start());
    follow(&said, &machine, &admin, "cluster", "");
    drop(agent);
    let (code, _, stderr) = leader(&start());
    assert_eq!(code, 0, "{stderr}");
    assert!(!target.requests().is_empty());
}

/// There is a key already, of an older program or of somebody else.
#[test]
fn a_machine_with_an_older_key_gets_a_certificate() {
    let [admin, machine] = [User::new(), User::new()];
    old_certificates(&admin, "old");
    admin.succeed("init --ca old --certs cluster");
    fs::create_dir(machine.path("certs")).unwrap();
    for (from, to) in [
        ("ca.crt", "ca.crt"),
        ("leader.crt", "leader.crt"),
        ("leader.key", "leader.key"),
        // A name of its own.
        ("agent.crt", "agent.pem"),
        ("agent.key", "agent.key"),
    ] {
        fs::copy(
            admin.path(&format!("old/{from}")),
            machine.path(&format!("certs/{to}")),
        )
        .unwrap();
    }
    let load = "--workers localhost:9 --url http://localhost:9/ --duration 1s --certs certs";
    let (code, _, stderr) = finish(&mut machine.command(&format!("leader {load}")));
    assert_ne!(code, 0);
    let request = command_in(&stderr, "netanvil-cli certs request");
    let (code, said, stderr) = finish(&mut machine.shell(request));
    assert_eq!(code, 0, "{stderr}");
    follow(&said, &machine, &admin, "cluster", "leader1");

    let (code, _, stderr) = finish(&mut machine.command("agent --certs certs"));
    assert_ne!(code, 0);
    assert!(stderr.contains("certs/agent.crt, but a key"), "{stderr}");
    // There is none.
    assert!(!stderr.contains(".csr"), "{stderr}");
    command_in(&stderr, "netanvil-cli certs request --certs certs <name");
    let said = machine.succeed("request localhost --certs certs");
    follow(&said, &machine, &admin, "cluster", "");

    let running = agent(&machine, "--certs certs");
    let target = recording::http();
    let (code, stderr) = leader(&machine, "--certs certs", &running, &target);
    assert_eq!(code, 0, "{stderr}");
    assert!(!target.requests().is_empty());
}

/// Somebody does not remember what was left to do.
#[test]
fn whoever_asks_twice_is_told_how_to_go_on() {
    let [admin, machine] = [User::new(), User::new()];
    admin.succeed("init --cluster --certs cluster");
    machine.succeed("request localhost --certs certs");
    for (args, waiting) in [
        ("request other --certs certs", "certs/agent"),
        ("renew agent --certs certs", "certs/agent.new"),
    ] {
        if waiting == "certs/agent.new" {
            machine.succeed(args);
        }
        let before = machine.contents();
        let refused = machine.fail(args, 1);
        assert_eq!(machine.contents(), before);
        for expected in [
            format!("{waiting}.csr still waits for its certificate"),
            format!("remove {waiting}.csr and {waiting}.key first"),
        ] {
            assert!(refused.contains(&expected), "{refused}");
        }
        follow(&refused, &machine, &admin, "cluster", "");
    }
    drop(agent(&machine, "--certs certs"));
}

#[test]
fn several_certificates_can_be_renewed_together() {
    let [admin, machine] = [User::new(), User::new()];
    admin.succeed("init --cluster --certs cluster");
    let said = machine.succeed("request localhost --certs certs");
    follow(&said, &machine, &admin, "cluster", "");
    // Whatever was done is said, also if the rest fails.
    let (code, stdout, stderr) = machine.certs("renew leader agent --certs certs");
    assert_eq!(code, 1);
    assert!(stderr.contains("there is nothing to renew"), "{stderr}");
    assert!(stderr.contains("certs request --as leader"), "{stderr}");
    assert!(stdout.contains("certs/agent.new.csr"), "{stdout}");
    follow(&stdout, &machine, &admin, "cluster", "");
    // That is said where the request is signed.
    let before = machine.contents();
    let refused = machine.fail("renew agent --for 1d --certs certs", 1);
    assert!(refused.contains("--for belongs to"), "{refused}");
    assert_eq!(machine.contents(), before);
    machine.fail("renew --certs certs", 2);
    machine.fail("renew agent --certs nowhere", 1);
}

/// The agent of this machine joins another cluster, but its leader does not.
#[test]
fn certificates_of_two_clusters_do_not_go_unnoticed() {
    let [admin, machine] = [User::new(), User::new()];
    for (cluster, request) in [
        ("one", "request --as leader"),
        ("two", "request localhost 127.0.0.1"),
    ] {
        admin.succeed(&format!("init --cluster --certs {cluster}"));
        let said = machine.succeed(&format!("{request} --certs certs"));
        // With another CA than before.
        follow(&said, &machine, &admin, cluster, cluster);
    }
    let about_leader = "certs/leader.crt: no CA in ca.crt has signed this";
    let renew = "netanvil-cli certs renew leader --certs certs";
    let list = machine.succeed("list --certs certs");
    assert!(list.contains(about_leader), "{list}");
    assert_eq!(command_in(&list, "netanvil-cli"), renew);
    // The same certificate again changes nothing, and still says so.
    let (code, said, stderr) = machine.certs("install localhost.crt --certs certs");
    assert_eq!(code, 0, "{stderr}");
    assert!(stderr.contains(about_leader), "{stderr}");
    // No key was replaced, so none has to be deleted.
    assert!(said.contains("has to be started again"), "{said}");
    assert!(!said.contains(".old"), "{said}");

    let target = recording::http();
    let running = agent(&machine, "--certs certs");
    let (code, stderr) = leader(&machine, "--certs certs", &running, &target);
    assert_ne!(code, 0);
    let warning = "no CA in certs/ca.crt has signed certs/leader.crt";
    assert!(stderr.contains(warning), "{stderr}");
    assert_eq!(command_in(&stderr, "netanvil-cli"), renew);
    let reason = "it does not trust the CA of the certificate of this leader";
    assert!(stderr.contains(reason), "{stderr}");
    assert!(stderr.contains("names what it has not signed"), "{stderr}");

    // It is no error, as the other side can trust another CA on purpose.
    let said = machine.succeed(command_in(&list, "renew"));
    follow(&said, &machine, &admin, "two", "");
    let (code, stderr) = leader(&machine, "--certs certs", &running, &target);
    assert_eq!(code, 0, "{stderr}");
    assert!(!stderr.contains(warning), "{stderr}");
    assert!(!machine.succeed("list --certs certs").contains("no CA in"));
}

/// The commands in the comments of an example, each in one line.
fn commands_of_comments(example: &str) -> Vec<String> {
    let comments = example.lines().filter_map(|line| line.strip_prefix("#   "));
    let text = comments.map(|line| line.to_owned() + "\n");
    let text = text.collect::<String>().replace("\\\n", "");
    text.lines().map(String::from).collect()
}

/// What an example has for this key, wherever that is.
fn values<'a>(example: &'a str, key: &str) -> Vec<&'a str> {
    let lines = example.lines().map(str::trim_start);
    let values = lines.filter_map(|line| line.strip_prefix(key)?.strip_prefix(": "));
    values.collect()
}

/// A directory with these files, like a secret that is mounted. There can be one with
/// the files of the last time.
fn mount_secret(user: &User, create: &str) {
    let mut words = create.split_whitespace();
    let dir = user.path(words.next().unwrap());
    let _ = fs::remove_dir_all(&dir);
    fs::DirBuilder::new().mode(0o755).create(&dir).unwrap();
    while let Some(word) = words.next() {
        assert_eq!(word, "--from-file", "{create}");
        let file = words.next().unwrap();
        let to = dir.join(Path::new(file).file_name().unwrap());
        fs::copy(user.path(file), &to).unwrap();
        fs::set_permissions(&to, fs::Permissions::from_mode(0o400)).unwrap();
    }
}

/// Everything but Kubernetes itself, and the names that it gives.
#[test]
fn the_example_for_kubernetes_works() {
    let example = include_str!("../../../examples/kubernetes.yaml");
    assert_eq!(values(example, "defaultMode"), ["0400"; 2]);
    assert_eq!(
        values(example, "mountPath"),
        ["/certs", "/certs", "/results"]
    );
    // What each program is started with.
    let args = example.split("args: ").skip(1).map(|args| {
        let args = args.split_inclusive(']').next().unwrap();
        serde_json::from_str::<Vec<String>>(args).unwrap().join(" ")
    });
    let args = args.zip(values(example, "secretName"));
    let args: Vec<_> = args
        .map(|(args, secret)| {
            let ours = [("/certs", secret), ("0.0.0.0:8081", "127.0.0.1:0")];
            with(&args, &ours).replace("/results", "results") + " --listen 127.0.0.1:0"
        })
        .collect();
    let [agent_args, leader_args] = &args[..] else {
        panic!("{args:?}");
    };

    let user = User::new();
    let run = |line: &str| {
        // Nobody can answer here.
        let line = line.replace("certs sign ", "certs sign --yes ");
        let line = line.replace("certs install ", "certs install --yes ");
        let (code, _, stderr) = finish(&mut user.shell(&line));
        assert_eq!(code, 0, "{line}: {stderr}");
    };
    let commands = commands_of_comments(example);
    let is_later = |line: &String| line.starts_with("netanvil-cli certs renew ");
    let (first, later) = commands.split_at(commands.iter().position(is_later).unwrap());
    let create = "kubectl create secret generic ";
    for line in first {
        match line.strip_prefix(create) {
            Some(secret) => mount_secret(&user, secret),
            None => run(line),
        }
    }
    let agent = Service::start(user.command(&format!("{agent_args} --cores 1")));
    let start_leader = || Service::start(user.command(leader_args));
    let leader = start_leader();

    run("netanvil-cli certs request --as operator --certs me");
    run("netanvil-cli certs sign me/operator.csr --as operator --name me --certs cluster");
    let ask = |address: &str, path: &str, client: &str, service: &Service| {
        let (host, port) = address.split_once(':').unwrap();
        assert!(values(example, "- port").contains(&port));
        let mut command = Command::new("curl");
        command.args(["--silent", "--show-error", "--fail", "--noproxy", "*"]);
        command.args(["--max-time", "60", "--cacert", "cluster/ca.crt"]);
        command.args(["--cert", &format!("{client}.crt")]);
        command.args(["--key", &format!("{client}.key")]);
        command.args(["--resolve", &format!("{host}:{}:127.0.0.1", service.port)]);
        command.arg(format!("https://{host}:{}{path}", service.port));
        let (code, _, stderr) = finish(&mut user.prepare(command));
        assert_eq!(code, 0, "{address}: {stderr}");
    };
    let (_, workers) = leader_args.split_once("--workers ").unwrap();
    let workers: Vec<_> = workers.split(' ').next().unwrap().split(',').collect();
    assert_eq!(workers.len(), 2);
    // The leader shows its agents what is in the secret.
    let ask_all = |leader: &Service| {
        for worker in &workers {
            ask(worker, "/info", "netanvil-leader/leader", &agent);
        }
        let api = "leader.default.svc.cluster.local:8080";
        ask(api, "/tests", "me/operator", leader);
    };
    ask_all(&leader);

    // The same twice, as nothing may be left that is in the way of the next time.
    let secret = |name: &str| fs::read(user.path("netanvil-leader").join(name)).unwrap();
    let mut leader = Some(leader);
    for _ in 0..2 {
        let before = ["leader.crt", "leader.key", "server.crt"].map(secret);
        for line in later {
            if let Some(secret) = line.strip_prefix(create) {
                let secret = secret.strip_suffix(" --dry-run=client -o yaml | kubectl apply -f -");
                mount_secret(&user, secret.unwrap());
            } else if line.starts_with("kubectl ") {
                assert_eq!(line, "kubectl rollout restart deployment/leader");
                drop(leader.take());
                leader = Some(start_leader());
            } else {
                run(line);
            }
        }
        let after = ["leader.crt", "leader.key", "server.crt"].map(secret);
        assert!(before[0] != after[0] && before[1] != after[1]);
        assert_eq!(before[2], after[2]);
        ask_all(leader.as_ref().unwrap());
    }
}

#[test]
fn prometheus_can_read_metrics_as_in_its_example() {
    let example = include_str!("../../../examples/prometheus.yml");
    let value = |key| values(example, key)[..].first().copied().unwrap();
    let there = |text: &str| with(text, &[("/etc/prometheus/netanvil", "certs")]);
    let [admin, user] = [User::new(), User::new()];
    // The services are on this machine.
    admin.succeed("init --certs cluster");
    let commands = commands_of_comments(example);
    let [prepare, request, renew] = &commands[..] else {
        panic!("{commands:?}");
    };
    // Whoever runs this test stands for the user who runs Prometheus.
    let options = "-d -o prometheus -g prometheus -m 700";
    let dir = prepare.strip_prefix(&format!("sudo install {options} "));
    let dir = user.path(&there(dir.unwrap()));
    fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    for command in [request, renew] {
        let command = command.strip_prefix("sudo -u prometheus ").unwrap();
        let (code, said, stderr) = finish(&mut user.shell(&there(command)));
        assert_eq!(code, 0, "{stderr}");
        follow(&said, &user, &admin, "cluster", "prometheus");
    }

    let agent = agent(&admin, "--certs cluster");
    let args = "leader-server --workers localhost:9 --listen 127.0.0.1:0 --results-dir results";
    let leader = Service::start(admin.command(&format!("{args} --certs cluster")));
    let file = |key| user.path(&there(value(key)));
    let prometheus = https(&Files {
        trusted: file("ca_file"),
        certificate: file("cert_file"),
        key: file("key_file"),
    });
    for service in [&agent, &leader] {
        let (scheme, path) = (value("scheme"), value("metrics_path"));
        let url = format!("{scheme}://localhost:{}{path}", service.port);
        let answer = prometheus.get(url).send().unwrap();
        assert_eq!(answer.status().as_u16(), 200);
        // Without it, Prometheus does not take the answer for metrics.
        let kind = answer.headers()["content-type"].to_str().unwrap();
        assert!(kind.starts_with("text/plain; version=0.0.4"), "{kind}");
        assert!(answer.text().unwrap().starts_with("# "));
    }
}

/// A section of netanvil-cli-certs(1).
fn section(heading: &str) -> &'static str {
    let manual = include_str!("../../../man/netanvil-cli-certs.1.scd");
    let (_, section) = manual.split_once(&format!("\n# {heading}\n")).unwrap();
    section.split("\n# ").next().unwrap()
}

/// Whoever looks into the directory can find out what everything is.
#[test]
fn the_manual_explains_every_file() {
    let user = User::new();
    user.succeed("init --certs certs");
    // What it replaces, and what it leaves for the next time.
    user.succeed("renew agent --certs certs");
    user.succeed("request localhost --certs certs");
    let files = section("FILES");
    let all = fs::read_dir(user.path("certs")).unwrap();
    let all = all.map(|entry| entry.unwrap().file_name().into_string().unwrap());
    let all: Vec<_> = all.collect();
    let others = ["agent.key.old", "agent.new.key", "certs.lock", "ca"];
    assert!(others.iter().all(|name| all.iter().any(|one| one == name)));
    for name in all {
        let is_explained = [format!("_{name}_"), format!("_{name}/_")];
        let is_explained = is_explained.iter().any(|name| files.contains(name));
        assert!(is_explained, "{name}");
    }
}

/// It has only these few words for each mistake.
#[test]
fn the_manual_explains_what_curl_says() {
    let section = section("WHEN A CONNECTION FAILS");
    let words = section
        .lines()
        .filter_map(|line| line.strip_prefix('_')?.strip_suffix('_'));
    let mut explained: Vec<_> = words.collect();

    let user = User::new();
    let now = SystemTime::now();
    let earlier = now - Duration::from_secs(100 * 24 * 60 * 60);
    let [ca, another] = [(); 2].map(|_| Ca::new(Scope::ThisMachine, earlier).unwrap());
    for (name, ca, time) in [
        ("own", &ca, now),
        // The certificate of a leader is valid for 90 days.
        ("ended", &ca, earlier),
        ("other", &another, now),
    ] {
        let places = Places::new(Some(user.path(name))).unwrap();
        let kinds = [Kind::Agent, Kind::Server, Kind::Leader];
        let dir = places.for_new_files().unwrap();
        dir.init(ca, &kinds, time).unwrap();
    }
    let agent = agent(&user, "--certs own");
    let ask = |ca: &str, client: Option<&str>, host: &str| {
        let mut command = Command::new("curl");
        command.args(["--silent", "--show-error", "--noproxy", "*"]);
        command.args(["--max-time", "60", "--cacert", &format!("{ca}/ca.crt")]);
        if let Some(client) = client {
            command.args(["--cert", &format!("{client}.crt")]);
            command.args(["--key", &format!("{client}.key")]);
        }
        let here = format!("agent.example:{}:127.0.0.1", agent.port);
        command.args(["--resolve", &here]);
        command.arg(format!("https://{host}:{}/info", agent.port));
        finish(&mut user.prepare(command))
    };
    let (code, _, stderr) = ask("own", Some("own/leader"), "localhost");
    assert_eq!(code, 0, "{stderr}");
    let elsewhere = "no alternative certificate subject name matches";
    for (ca, client, host, said) in [
        ("own", None, "localhost", "certificate required"),
        ("own", Some("other/leader"), "localhost", "unknown ca"),
        (
            "own",
            Some("ended/leader"),
            "localhost",
            "certificate expired",
        ),
        (
            "own",
            Some("own/server"),
            "localhost",
            "unsupported certificate",
        ),
        (
            "other",
            Some("own/leader"),
            "localhost",
            "unable to get local issuer certificate",
        ),
        // What is best known of all, but not for a client.
        ("own", Some("own/ca/ca"), "localhost", "certificate unknown"),
        ("own", Some("own/leader"), "agent.example", elsewhere),
    ] {
        let (code, _, stderr) = ask(ca, client, host);
        assert!(code != 0 && stderr.contains(said), "{said}: {stderr}");
        let known = explained.iter().position(|words| *words == said);
        explained.remove(known.unwrap_or_else(|| panic!("{said} is not explained")));
    }
    assert!(explained.is_empty(), "{explained:?}");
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
        let expected = match args.starts_with("request") {
            true => "still waits for its certificate",
            false => "exists already",
        };
        assert!(error.contains(expected), "{error}");
        assert_eq!(user.contents(), before, "{args}");
    }
    // Not even by a CA of another kind.
    let before = user.contents();
    for args in ["init --cluster", "init --ca foreign"] {
        let error = user.fail(args, 1);
        assert!(error.contains("--certs with another directory"), "{error}");
    }
    assert_eq!(user.contents(), before);
    // It is said before anybody has to answer a question.
    let sign = "sign agent/agent.csr --as agent --certs cluster";
    let error = user.fail(sign, 1);
    let advice = "exists already, so nothing was changed. The certificate gets the name of the \
                  request, so give a copy of that another name";
    assert!(error.contains(advice), "{error}");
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
    assert_eq!(signed_by(&user, "cluster"), 1);
}

/// How many certificates the CA in a directory has signed.
fn signed_by(user: &User, dir: &str) -> usize {
    let list = user.succeed(&format!("list --certs {dir}"));
    let heading = format!("Signed by the CA in {dir}/ca:");
    let signed = list.lines().skip_while(|line| *line != heading);
    signed.count().checked_sub(1).expect("the heading")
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
        let args = format!("sign {name} --as agent --name node1 --for 12h --certs cluster");
        let (question, has_worked) = answer(&user, &args, "Sign it?", typed);
        for expected in ["agent node1", "agent.example, 10.0.0.2", key.trim()] {
            assert!(question.contains(expected), "{question}");
        }
        assert_eq!(has_worked, is_yes, "{typed:?}");
        assert_eq!(user.path(&format!("{i}.crt")).exists(), is_yes);
        signed += usize::from(is_yes);
        assert_eq!(signed_by(&user, "cluster"), signed, "{typed:?}");
    }
}

/// Type an answer to a question of `netanvil-cli certs`. Returns what was shown
/// before, and whether the command has done its work.
fn answer(user: &User, args: &str, question: &str, typed: &str) -> (String, bool) {
    let (mut person, program) = terminal();
    let mut command = user.command(&format!("certs {args}"));
    command.stdin(program.try_clone().unwrap()).stderr(program);
    let process = command.stdout(Stdio::null()).spawn().unwrap();
    let mut process = Running(process);
    // It has the terminal open as well, and would keep it if the program ends early.
    drop(command);
    let mut shown = String::new();
    let mut byte = [0];
    while !shown.ends_with(&format!("{question} [y/N] ")) {
        assert_eq!(person.read(&mut byte).unwrap(), 1, "{shown}");
        shown.push(byte[0].into());
    }
    person.write_all(typed.as_bytes()).unwrap();
    (shown, process.0.wait().unwrap().success())
}

/// It decides who controls the machine.
#[test]
fn a_ca_is_only_trusted_after_a_clear_yes() {
    let user = User::new();
    for (ca, names) in [("one", ["a", "b"]), ("two", ["c", "d"])] {
        user.succeed(&format!("init --cluster --certs {ca}"));
        if ca == "one" {
            user.succeed("request agent.example --certs agent");
        }
        for name in names {
            let request = user.path(&format!("{name}.csr"));
            fs::copy(user.path("agent/agent.csr"), request).unwrap();
            let sign = format!("sign {name}.csr --as agent --name {name} --yes --certs {ca}");
            user.succeed(&sign);
        }
    }
    let fingerprint = |ca: &str| {
        let list = user.succeed(&format!("list --certs {ca}"));
        let (_, fingerprint) = list.lines().next().unwrap().split_once(": ").unwrap();
        fingerprint.to_owned()
    };
    let [one, two] = ["one", "two"].map(fingerprint);
    assert_ne!(one, two);
    let trusts = |ca: &str| {
        let own = fs::read(user.path("agent/ca.crt")).ok();
        own == fs::read(user.path(&format!("{ca}/ca.crt"))).ok()
    };

    let question = "Is this the right CA?";
    let first = "install a.crt one/ca.crt --certs agent";
    let before = user.contents();
    let error = user.fail(first, 1);
    for expected in ["Certificate for the agent a", &one, "--yes"] {
        assert!(error.contains(expected), "{error}");
    }
    for no in ["\n", "no\n"] {
        let (shown, has_worked) = answer(&user, first, question, no);
        assert!(shown.contains(&one) && !has_worked, "{shown}");
        assert_eq!(user.contents(), before);
    }
    let (_, has_worked) = answer(&user, first, question, "y\n");
    assert!(has_worked && trusts("one"));

    // No question where nothing changes, whether the CA comes along or not.
    user.succeed("install b.crt --certs agent");
    user.succeed("install a.crt one/ca.crt --certs agent");
    // Another CA would take the machine away from the first.
    let other = "install c.crt two/ca.crt --certs agent";
    let before = user.contents();
    let (shown, has_worked) = answer(&user, other, question, "n\n");
    assert!(!has_worked, "{shown}");
    let would = format!("would trust the CA:     {two}");
    let would_not = format!("would not trust this one any more: {one}");
    for expected in [would, would_not] {
        assert!(shown.contains(&expected), "{shown}");
    }
    assert_eq!(user.contents(), before);
    user.succeed(&format!("{other} --yes"));
    assert!(trusts("two"));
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
        ("request 0.0.0.0 --certs new", 1, "only good for listening"),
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
        ("install --certs agent", 2, "<FILE>"),
        (
            "install agent/agent.csr --certs agent --yes",
            1,
            "there is no certificate in it",
        ),
        (
            "install try-out/agent.crt try-out/ca.crt --certs agent --yes",
            1,
            "this is not the key of",
        ),
        (
            "install try-out/server.crt try-out/ca.crt --certs agent --yes",
            1,
            "certs request ADDRESS... --as server",
        ),
        (
            "install try-out/agent.crt --certs nowhere --yes",
            1,
            "there is no nowhere/agent.key",
        ),
        ("list --certs nowhere", 1, "no certificates in nowhere"),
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
    let mut after = user.contents();
    // It is there for the next time.
    let lock = after.remove(&user.path(".config/netanvil/certs.lock"));
    assert_eq!(lock, Some((0o600, vec![])));
    assert_eq!(after, before);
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
