//! Runs the real binary: a leader daemon has users, who log in there.

mod clients;
mod home;
mod logins;

use std::ffi::CString;
use std::fs;
use std::future::Future;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::Arc;

use clients::https;
use home::{
    command_in, finish, has_openssh, in_the_readme, soon, terminal, with, Running, Service, User,
    PUBLIC_KEY,
};
use netanvil_certs::testing::{access, machine};
use netanvil_certs::{Details, Files, LeaderFiles, UserCa};
use netanvil_login::roles;
use netanvil_serve::{Answer, Door, Kind, Port, Refused, Routes, Visit};
use reqwest::blocking::Client;
use serde_json::{json, Value};

/// A machine on which a leader daemon runs. It is made as somebody who tries that would do
/// it.
struct Daemon {
    machine: User,
    service: Service,
}

const DAEMON: &str = "netanvil-cli leader-server --workers 127.0.0.1:9 --listen 127.0.0.1:0 \
                      --results-dir results";

impl Daemon {
    /// With a first user, who can do everything.
    fn start(operator: &str, user: &User) -> Self {
        let machine = User::new();
        machine.succeed("init");
        add(&machine, operator, "operator", user);
        Self {
            service: Service::start(machine.shell(DAEMON)),
            machine,
        }
    }

    fn address(&self) -> String {
        format!("localhost:{}", self.service.port)
    }

    /// The options for the first login. The machine shows them for a new user, too.
    fn options(&self) -> String {
        let list = self.machine.succeed("list");
        let start = list.find("sha256:").unwrap();
        let fingerprint = &list[start..start + "sha256:".len() + 64];
        format!("--ssh-key key --ca-fingerprint {fingerprint}")
    }

    /// Log in for the first time. Returns the files that somebody has afterwards.
    fn log_in(&self, name: &str, user: &User) -> Files {
        let (address, options) = (self.address(), self.options());
        user.run(&format!(
            "netanvil-cli login {address} --name {name} {options}"
        ));
        self.files_of(user)
    }

    /// Where a login puts everything if nobody says anything else.
    fn files_of(&self, user: &User) -> Files {
        let place = format!(".config/netanvil-logins/localhost_{}", self.service.port);
        files_in(user.path(&place))
    }

    fn url(&self, path: &str) -> String {
        format!("https://{}{path}", self.address())
    }

    /// The status of an answer, and the reason if it is a refusal.
    fn get(&self, client: &Client, path: &str) -> (u16, String) {
        let answer = client.get(self.url(path)).send();
        let answer = answer.unwrap_or_else(|e| panic!("{path}: {e:?}"));
        (answer.status().as_u16(), reason(answer))
    }

    fn submit(&self, client: &Client) -> (u16, String) {
        let test = json!({
            "targets": ["http://127.0.0.1:1/"],
            "duration": "1s",
            "rate": {"type": "Static", "rps": 1.0},
        });
        let answer = client.post(self.url("/tests")).json(&test).send().unwrap();
        (answer.status().as_u16(), reason(answer))
    }

    /// The lines of the audit log.
    fn audit(&self) -> Vec<Value> {
        let lines = fs::read_to_string(self.machine.path("results/audit.jsonl")).unwrap();
        let lines = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap());
        lines.collect()
    }
}

fn reason(answer: reqwest::blocking::Response) -> String {
    let answer: Value = answer.json().unwrap();
    answer["error"].as_str().unwrap_or_default().into()
}

fn files_in(dir: PathBuf) -> Files {
    Files {
        trusted: dir.join("ca.crt"),
        certificate: dir.join("client.crt"),
        key: dir.join("client.key"),
    }
}

/// Add somebody whose SSH key is in the file `key` of his home directory, and return what
/// the machine of the daemon says to that.
fn add(machine: &User, name: &str, role: &str, user: &User) -> String {
    let public = format!("{name}.pub");
    fs::copy(user.path("key.pub"), machine.path(&public)).unwrap();
    machine.run(&format!(
        "netanvil-cli users add {name} --as {role} --ssh-key {public} --results-dir results"
    ))
}

/// Somebody with an SSH key.
fn person() -> User {
    let person = User::new();
    person.new_ssh_key("key", "ed25519", "");
    person
}

fn details(files: &Files) -> Details {
    Details::from_pem(&fs::read(&files.certificate).unwrap()).unwrap()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// From an empty list of users to the first test, and to the next login.
#[test]
fn somebody_uses_a_daemon_as_the_readme_says() {
    if !has_openssh() {
        return;
    }
    let steps = in_the_readme("Running as a daemon (server mode)");
    let [add, start, log_in, submit, watch] = &steps[..] else {
        panic!("{steps:?}");
    };
    let [machine, ann] = [User::new(), User::new()];
    machine.succeed("init");
    fs::create_dir(ann.path(".ssh")).unwrap();
    ann.new_ssh_key(".ssh/id_ed25519", "ed25519", "");
    fs::copy(ann.path(".ssh/id_ed25519.pub"), machine.path("ann.pub")).unwrap();
    let said = machine.run(add);
    let start = with(start, &[("10.0.0.2:9090,10.0.0.3:9090", "127.0.0.1:9")]);
    let service = Service::start(machine.shell(&(start + " --listen 127.0.0.1:0")));

    // The machine shows the same command, with its own name and its own CA.
    let shown = command_in(&said, "netanvil-cli login ");
    let last = |command: &str| command.split_whitespace().last().unwrap().to_owned();
    let values = [
        ("leader.example.com", "localhost"),
        ("~/.ssh/id_ed25519", "KEY"),
        (&last(log_in), &last(shown)),
    ];
    let words: Vec<_> = log_in.split_whitespace().collect();
    assert_eq!(with(&words.join(" "), &values), shown);

    let address = format!("localhost:{}", service.port);
    let log_in = with(
        log_in,
        &[
            ("leader.example.com", &address),
            (&last(log_in), &last(shown)),
        ],
    );
    let said = ann.run(&log_in);
    let expected = format!("ann is logged in as operator at {address} until ");
    assert!(said.starts_with(&expected), "{said}");
    let quietly = "--fail --silent --show-error";
    let list = format!("{} {quietly}", command_in(&said, "curl "));
    let tests: Value = serde_json::from_str(&ann.run(&list)).unwrap();
    assert_eq!(tests, json!({"tests": []}));

    let place = format!(".config/netanvil-logins/localhost_{}", service.port);
    let place = ann.path(&place);
    let submit = with(submit, &[("leader.example.com:8080", &address)]);
    let mut submit = ann.shell(&format!("{submit} {quietly}"));
    let (code, answer, stderr) = finish(submit.current_dir(&place));
    assert_eq!(code, 0, "{stderr}");
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["test"]["submitted_by"]["name"], "ann", "{answer}");
    // This is only for a terminal, but it knows by then that she has logged in.
    let error = ann.refused(&with(watch, &[("leader.example.com", &address)]));
    assert!(error.contains("cannot show a test here"), "{error}");

    // Nothing has to be said again.
    let files = files_in(place.clone());
    let read = |files: &Files| [&files.key, &files.certificate].map(|path| fs::read(path).unwrap());
    let before = read(&files);
    assert!(ann.run("netanvil-cli login").starts_with(&expected));
    let after = read(&files);
    assert!(before.iter().zip(&after).all(|(old, new)| old != new));
    ann.run(&list);

    // Nobody else on the machine can read any of it.
    assert_eq!(mode(&place), 0o700);
    assert_eq!(mode(&files.key), 0o600);
}

/// As the manual says: whatever the old leader had is in other hands.
#[test]
fn a_leader_is_replaced_after_a_break_in() {
    if !has_openssh() {
        return;
    }
    let [admin, node, first, next] = [(); 4].map(|()| User::new());
    admin.succeed("init --cluster --certs cluster");
    let carry = |from: PathBuf, to: PathBuf| assert!(fs::copy(from, to).unwrap() > 0);
    let join = |machine: &User, name: &str, kinds: &[(&str, &str)]| {
        for (kind, address) in kinds {
            machine.succeed(&format!("request {address} --as {kind}"));
            let request = machine.path(&format!(".config/netanvil/{kind}.csr"));
            carry(request, admin.path("new.csr"));
            admin.succeed(&format!(
                "sign new.csr --as {kind} --name {name} --yes --certs cluster"
            ));
            fs::rename(admin.path("new.crt"), machine.path("new.crt")).unwrap();
            for name in ["ca.crt", "crl.pem"] {
                carry(admin.path("cluster").join(name), machine.path(name));
            }
            machine.succeed("install new.crt ca.crt crl.pem --yes");
        }
    };
    let of_a_leader = [("leader", ""), ("server", "localhost")];
    join(&node, "node", &[("agent", "localhost")]);
    join(&first, "first", &of_a_leader);
    let agent = Service::start(node.command("agent --listen 127.0.0.1:0 --cores 1"));
    let workers = format!("localhost:{}", agent.port);
    let start = |machine: User| Daemon {
        service: Service::start(machine.shell(&with(DAEMON, &[("127.0.0.1:9", &workers)]))),
        machine,
    };
    let ann = person();
    add(&first, "ann", "operator", &ann);
    let old = start(first);
    let of_ann = https(&old.log_in("ann", &ann));
    assert_eq!(old.get(&of_ann, "/agents").0, 200);

    // The machine is off, and somebody has a copy of it.
    drop(old.service);
    let thief = old.machine;
    let target = netanvil_test_servers::recording::http();
    let use_agent = || {
        let test = format!(
            "leader --workers {workers} --url http://{}/ --rps 50 --duration 1s",
            target.addr
        );
        let (code, _, stderr) = finish(&mut thief.command(&test));
        (code, stderr)
    };
    let (code, stderr) = use_agent();
    assert_eq!(code, 0, "{stderr}");

    let said = admin.succeed("revoke first --yes --certs cluster");
    let (_, about_its_api) = said.split_once("\nThe users of a server ").unwrap();
    let expected = "could still answer there:\n  localhost until 20";
    assert!(about_its_api.contains(expected), "{said}");
    join(&next, "next", &of_a_leader);
    fs::create_dir(next.path("results")).unwrap();
    let users = "results/users.json";
    carry(thief.path(users), next.path(users));
    let list = next.run("netanvil-cli users list --results-dir results");
    assert!(list.contains("ann  operator"), "{list}");
    let new = start(next);
    let old_login = of_ann.get(new.url("/agents")).send();
    assert!(old_login.is_err(), "{old_login:?}");
    let of_ann = https(&new.log_in("ann", &ann));

    let revoked = admin.succeed("list --certs cluster");
    let mut agents = Value::Null;
    soon("the agent has got the list", || {
        let answer = of_ann.get(new.url("/agents")).send().unwrap();
        agents = answer.json().unwrap();
        let number = &agents["agents"][0]["revocation_lists"][0]["number"];
        let number = number.as_str().unwrap_or("none");
        // Both certificates of the old leader are in it.
        revoked.contains(&format!("Its list is number {number}, with 2 revoked"))
    });
    // What was going on while nobody looked.
    let used_by = &agents["agents"][0]["last_uses"][0]["leader"];
    assert_eq!(used_by, "first", "{agents}");
    let (code, stderr) = use_agent();
    assert!(code == 1 && stderr.contains("revoked"), "{code}: {stderr}");
}

/// Whoever works with the leader at this moment does not have to come back for that.
#[test]
fn a_change_of_the_list_counts_within_seconds() {
    if !has_openssh() {
        return;
    }
    let [ann, robot] = [person(), person()];
    let daemon = Daemon::start("ann", &ann);
    let machine = &daemon.machine;
    let users =
        |args: &str| machine.run(&format!("netanvil-cli users --results-dir results {args}"));
    // For somebody who is added while the daemon runs, too.
    add(machine, "robot", "submitter", &robot);
    let of_ann = https(&daemon.log_in("ann", &ann));
    // Each of them keeps a connection.
    let of_robot = https(&daemon.log_in("robot", &robot));
    for client in [&of_ann, &of_robot] {
        assert_eq!(daemon.submit(client).0, 200);
    }

    // A test of the robot has to wait for the agents, as the daemon would store that.
    let stored = fs::read_dir(machine.path("results")).unwrap();
    let mut tests = stored.filter_map(|file| {
        let path = file.unwrap().path();
        let name = path.file_name()?.to_str()?;
        let is_test = name.starts_with("t-") && name.ends_with(".json");
        is_test.then(|| serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap())
    });
    let of_the_robot = |test: &Value| test["info"]["submitted_by"]["name"] == "robot";
    let mut test = tests.find(of_the_robot).unwrap();
    test["info"]["id"] = "t-waiting".into();
    test["info"]["status"] = "queued".into();
    fs::write(machine.path("results/t-waiting.json"), test.to_string()).unwrap();

    // The leader keeps the tests of somebody who is gone, and there is no other one than
    // those that the command names.
    let said = users("remove robot");
    let gone = (403, "robot was removed from the list of users".into());
    assert_eq!(daemon.submit(&of_robot), gone);
    assert!(said.starts_with("robot was removed.\n"), "{said}");
    let test = "The test t-waiting of robot is waiting.\n";
    for expected in [test, "An operator can stop them.\n"] {
        assert!(said.contains(expected), "{said}");
    }
    soon("the robot can go on", || {
        daemon.get(&of_robot, "/tests") == gone
    });
    // This is somebody else, even with the same key.
    add(machine, "robot", "submitter", &robot);
    robot.run("netanvil-cli login");
    assert_eq!(daemon.get(&of_robot, "/tests").0, 403);
    let again = https(&daemon.files_of(&robot));
    assert_eq!(daemon.get(&again, "/tests").0, 200);
    let said = users("remove robot");
    assert!(!said.contains("The test"), "{said}");

    let said = users("set ann --as viewer");
    assert!(said.contains("ann  viewer"), "{said}");
    let is_refused = |because: &str| {
        let (status, why) = daemon.get(&of_ann, "/tests");
        status == 403 && why.starts_with(because)
    };
    soon("Ann can go on as before", || {
        is_refused("operator ann is now viewer ann. To log in again: netanvil-cli login")
    });
    // That does not bring back what has ended.
    users("set ann --as operator");
    soon("nobody has read the list again", || {
        is_refused("a change in the list of users has ended this login of ann")
    });
    users("set ann --as viewer");
    ann.run("netanvil-cli login");
    let of_ann = https(&daemon.files_of(&ann));
    assert_eq!(daemon.get(&of_ann, "/tests").0, 200);
    let (status, why) = daemon.submit(&of_ann);
    assert_eq!(status, 403);
    let how = "netanvil-cli users set";
    assert!(
        why.contains("to submit tests you need") && why.contains(how),
        "{why}"
    );

    // The next CA counts without a restart as well, and the old one does not. A command that
    // was killed has left something, and that is gone afterwards.
    let left = machine.path("results/.netanvil-new-1234");
    fs::create_dir(&left).unwrap();
    fs::write(left.join("ca.key"), "a key").unwrap();
    let said = users("reset-ca");
    assert!(said.contains("Everybody has to log in again"), "{said}");
    assert!(!left.exists());
    soon("the old CA still counts", || {
        !of_ann
            .get(daemon.url("/tests"))
            .send()
            .is_ok_and(|answer| answer.status() == 200)
    });
    ann.run("netanvil-cli login");
    let of_ann = https(&daemon.files_of(&ann));
    assert_eq!(daemon.get(&of_ann, "/tests").0, 200);

    // Who has come in, and by which key, and as whom.
    let key = users("list");
    let audit = daemon.audit();
    let logins = audit.iter().filter(|line| line["path"] == "/login");
    let logins: Vec<_> = logins.collect();
    let names = logins.iter().map(|line| [&line["name"], &line["kind"]]);
    let names: Vec<_> = names.collect();
    let expected = [
        ["ann", "operator"],
        ["robot", "submitter"],
        ["robot", "submitter"],
        ["ann", "viewer"],
        ["ann", "viewer"],
    ];
    let expected = expected.map(|names| names.map(Value::from));
    let expected: Vec<_> = expected.iter().map(|names| names.each_ref()).collect();
    assert_eq!(names, expected);
    for line in logins.iter().filter(|line| line["name"] == "ann") {
        let subject = line["proof"]["subject"].as_str().unwrap();
        assert!(
            subject.starts_with("SHA256:") && key.contains(subject),
            "{line}"
        );
    }
}

/// Whoever has copied the files of a login can do nothing with them any more.
#[test]
fn the_logins_of_a_user_can_be_ended() {
    let keys = [PUBLIC_KEY.into(), PUBLIC_KEY.replace("Hh8g", "Hh8h")];
    let [ann, bob] = keys.map(|key: String| {
        let user = User::new();
        fs::write(user.path("key.pub"), key).unwrap();
        user
    });
    let daemon = Daemon::start("ann", &ann);
    let machine = &daemon.machine;
    add(machine, "bob", "submitter", &bob);
    let files = ["results", "results/users.json", ".config/netanvil/ca.crt"];
    let [results, list, ca] = files.map(|path| machine.path(path));
    let log_in = |name, to| {
        let files = logins::log_in(name, &results, &list, &ca, machine.path(to));
        https(&files)
    };
    let of_ann = ["one", "two"].map(|to| log_in("ann", to));
    let of_bob = log_in("bob", "three");
    for client in of_ann.iter().chain([&of_bob]) {
        assert_eq!(daemon.submit(client).0, 200);
    }
    machine.run("netanvil-cli users set ann --end-logins --results-dir results");
    for client in &of_ann {
        let (status, why) = daemon.submit(client);
        assert_eq!(status, 403, "{why}");
        assert!(why.contains("has ended this login of ann"), "{why}");
    }
    for client in [&of_bob, &log_in("ann", "one")] {
        assert_eq!(daemon.submit(client).0, 200);
    }
}

/// A list of users is only good if what is in it means something.
#[test]
fn a_mistake_in_a_command_about_users_changes_nothing() {
    if !has_openssh() {
        return;
    }
    let machine = User::new();
    for (name, kind) in [("a", "ed25519"), ("b", "ecdsa"), ("old", "rsa")] {
        machine.new_ssh_key(name, kind, "");
    }
    let add = "add ann --as operator --ssh-key a.pub";
    let said = machine.run(&format!("netanvil-cli users --results-dir results {add}"));
    // There are no certificates here from which it could know more.
    for expected in [
        "results is new.",
        "ann can log in as operator.\n",
        "netanvil-cli login LEADER --name ann --ssh-key KEY --ca FILE\n",
        "LEADER is the name of the machine",
        "FILE is the one with the CA",
    ] {
        assert!(said.contains(expected), "{said}");
    }
    assert_eq!(mode(&machine.path("results")), 0o700);
    let list = machine.path("results/users.json");
    assert_eq!(mode(&list), 0o600);
    let before = fs::read(&list).unwrap();
    for (args, reason) in [
        (
            "add ann --as viewer --ssh-key b.pub",
            "in the list of users already",
        ),
        (
            "add bob --as viewer --ssh-key a.pub",
            "cannot belong to both ann and bob",
        ),
        (
            "add bob --as viewer --ssh-key a",
            "is a private key, which only its owner may have",
        ),
        ("add bob --as viewer --ssh-key old.pub", "ssh-rsa"),
        (
            "add bob --as viewer --ssh-key none.pub",
            "cannot read none.pub",
        ),
        (
            "add bob --as viewer --ssh-key results/users.json",
            "results/users.json: ",
        ),
        // Nobody is added or let in who could do nothing.
        (
            "add bob --as viewer --ssh-key b.pub --until 2026-01-31",
            "the last day ended at 2026-01-31 23:59 UTC",
        ),
        (
            "set ann --as viewer --until 2026-01-31",
            "netanvil-cli users remove NAME",
        ),
        ("set bob --as viewer", "bob is not in the list of users"),
        ("set ann", "nothing to change"),
        (
            "set ann --remove-ssh-key SHA256:none",
            "ann has no SSH key \"SHA256:none\"",
        ),
        ("set ann --add-ssh-key a.pub", "is in the list twice"),
        ("remove bob", "bob is not in the list of users"),
        // Not a half of it.
        ("remove ann bob", "bob is not in the list of users"),
        (
            "list --users none.json",
            "there is no proper list of users at none.json",
        ),
    ] {
        let error = machine.refused(&format!("netanvil-cli users --results-dir results {args}"));
        assert!(error.contains(reason), "{args}: {error}");
        assert_eq!(fs::read(&list).unwrap(), before, "{args}");
    }
    // Nobody could log in as these.
    for args in [
        "add bob --as agent --ssh-key b.pub",
        "add bob --as leader --ssh-key b.pub",
        "add bob --as server --ssh-key b.pub",
        "add bob --as viewer",
        "add bob --ssh-key b.pub",
        "add bob --as viewer --ssh-key b.pub --until tomorrow",
        "set ann --as leader",
        "remove",
    ] {
        let line = format!("netanvil-cli users --results-dir results {args}");
        let (code, _, stderr) = finish(&mut machine.shell(&line));
        assert_eq!(code, 2, "{args}: {stderr}");
        assert_eq!(fs::read(&list).unwrap(), before, "{args}");
    }

    let set = |args: &str| {
        machine.run(&format!(
            "netanvil-cli users --results-dir results set ann {args}"
        ))
    };
    let fingerprint = |said: &str| {
        let start = said.find("SHA256:").unwrap();
        said[start..].split([',', '\n']).next().unwrap().to_owned()
    };
    let first = fingerprint(&set("--until 2100-01-31"));
    let said = set("--add-ssh-key b.pub --as viewer");
    for expected in [
        "ann  viewer  until 2100-01-31 23:59 UTC",
        &format!("ssh-key {first}, ssh-key SHA256:"),
    ] {
        assert!(said.contains(expected), "{said}");
    }
    let said = set(&format!("--remove-ssh-key {first} --until never"));
    assert!(!said.contains(&first) && !said.contains("until"), "{said}");
    // The last one would leave somebody who can never log in.
    let last = fingerprint(&said);
    let error = machine.refused(&format!(
        "netanvil-cli users --results-dir results set ann --remove-ssh-key {last}"
    ));
    assert!(error.contains("ann has nothing to log in with"), "{error}");
}

/// The daemon could not read what somebody else has put there.
#[test]
fn only_the_user_of_the_daemon_changes_its_list() {
    use std::os::unix::fs::{chown, MetadataExt};
    if !has_openssh() {
        return;
    }
    let machine = person();
    let results = machine.path("results");
    fs::create_dir(&results).unwrap();
    // Without the rights to give something away, somebody else has to have something.
    let dir = match chown(&results, Some(12345), None) {
        Ok(()) => results,
        Err(_) => PathBuf::from("/etc"),
    };
    let owner = fs::metadata(&dir).unwrap().uid();
    for args in [
        "add ann --as operator --ssh-key key.pub",
        "set ann --as operator",
        "remove ann",
        "reset-ca",
    ] {
        let line = format!("netanvil-cli users --results-dir \"$0\" {args}");
        let mut command = Command::new("sh");
        command.args(["-c", &format!("exec {line}")]).arg(&dir);
        let (code, _, stderr) = finish(&mut machine.prepare(command));
        assert_eq!(code, 1, "{stderr}");
        assert!(
            stderr.contains(&format!("sudo -u '#{owner}'")),
            "{args}: {stderr}"
        );
    }

    // Before there is a daemon.
    let add = "add ann --as operator --ssh-key key.pub";
    let said = machine.run(&format!(
        "netanvil-cli users --results-dir srv/netanvil/results {add}"
    ));
    let expected = ["srv is new.", "chown -R USER srv\n"];
    assert!(expected.iter().all(|text| said.contains(text)), "{said}");
    // Not even root can create anything there.
    let error = machine.refused(&format!(
        "netanvil-cli users --results-dir /proc/netanvil/results {add}"
    ));
    let remedy = "sudo install -d -o USER -m 700 /proc/netanvil/results";
    assert!(error.contains(remedy), "{error}");
}

/// Each says what to do.
#[test]
fn whoever_cannot_log_in_is_told_why() {
    if !has_openssh() {
        return;
    }
    let ann = person();
    ann.new_ssh_key("other", "ed25519", "");
    let daemon = Daemon::start("ann", &ann);
    let (address, options) = (daemon.address(), daemon.options());
    let agent = Service::start(
        daemon
            .machine
            .shell("netanvil-cli agent --listen 127.0.0.1:0 --cores 1"),
    );
    let agent = format!("localhost:{}", agent.port);
    let other = format!("sha256:{}", "0".repeat(64));
    fs::copy(
        daemon.machine.path(".config/netanvil/ca.crt"),
        ann.path("ca.crt"),
    )
    .unwrap();
    // Another CA that has not signed anything here.
    ann.succeed("init --certs elsewhere");
    // Accepts connections and closes them.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in silent.incoming().flatten() {
            let _ = stream.read(&mut [0; 1000]);
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
        }
    });
    let name = "--name ann --ssh-key key";
    let before = ann.contents();
    for (line, reason) in [
        (
            String::new(),
            "nobody has logged in here yet, so name the leader",
        ),
        (address.clone(), "whether localhost:"),
        (
            format!("{address} {options}"),
            "this needs a --name for the first time",
        ),
        (
            format!("{address} --name ann --ca ca.crt"),
            "this needs an --ssh-key for the first time",
        ),
        (
            format!("{address} --name ann --ca ca.crt --ssh-key none"),
            "there is no SSH key",
        ),
        (
            format!("{address} {name} --ca-fingerprint {other}"),
            "no CA with the fingerprint",
        ),
        (
            format!("{address} {name} --ca elsewhere/ca.crt"),
            "another CA has signed",
        ),
        (
            format!("{address} --name bob --ca ca.crt --ssh-key key"),
            "the login was refused. Either the proof is wrong, or the leader's list",
        ),
        (
            format!("{address} --name ann --ca ca.crt --ssh-key other"),
            "the login was refused",
        ),
        (
            format!("{agent} {name} --ca ca.crt"),
            "its certificate is of kind agent",
        ),
        (
            format!("localhost:{port} {name} --ca ca.crt"),
            "it does not use TLS",
        ),
        (
            format!("localhost:1 {name} --ca ca.crt"),
            "Does the leader daemon run, and is this its port?",
        ),
    ] {
        let error = ann.refused(&format!("netanvil-cli login {line}"));
        assert!(error.contains(reason), "{line}: {error}");
        // Nothing of that is remembered, and no key is left behind.
        assert_eq!(ann.contents(), before, "{line}");
    }
    // Only the administrator hears what was wrong. The second one is only counted.
    let audit = daemon.audit();
    let [refused] = &audit[..] else {
        panic!("{audit:?}");
    };
    assert_eq!(refused["path"], "/login", "{refused}");
    assert_eq!(refused["status"], 403, "{refused}");
    let why = refused["error"].as_str().unwrap();
    let expected = "belongs to ann, but somebody wanted to log in with it as bob";
    assert!(why.contains(expected), "{why}");
}

/// A leader that is not what it should be, although it has a certificate.
struct Rude(Arc<LeaderFiles>);

impl Door for Rude {
    fn config(&self) -> Arc<rustls::ServerConfig> {
        self.0.door()
    }

    fn answer(
        &self,
        _: Visit,
    ) -> Pin<Box<dyn Future<Output = Result<Answer, Refused>> + Send + '_>> {
        Box::pin(async { Err(Refused::forbidden("go away\u{1b}[2J\u{7}")) })
    }
}

/// It could clear the screen, or do worse things.
#[test]
fn a_leader_cannot_control_the_terminal() {
    if !has_openssh() {
        return;
    }
    let (machine, ann, tmp) = (machine(), person(), tempfile::tempdir().unwrap());
    let users = tmp.path().join(UserCa::DIR);
    UserCa::open(&users, machine.now()).unwrap();
    let files = machine.dir().files(Kind::Server);
    let door = files.leader(&users, machine.clock()).unwrap();
    let service =
        netanvil_serve::Service::bind(Port::LeaderServer, "127.0.0.1:0", access(Kind::Server));
    let mut service = service.unwrap();
    service.set_door(Arc::new(Rude(door)));
    let port = service.local_addr().unwrap().port();
    std::thread::spawn(|| {
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        let runtime = runtime.enable_all().build().unwrap();
        runtime.block_on(service.serve(Routes::default()))
    });
    fs::copy(machine.dir().trusted(), ann.path("ca.crt")).unwrap();
    let error = ann.refused(&format!(
        "netanvil-cli login localhost:{port} --name ann --ca ca.crt --ssh-key key"
    ));
    assert!(error.contains("go away"), "{error:?}");
    let controls = error.trim_end().chars().filter(|c| c.is_control());
    assert_eq!(controls.count(), 0, "{error:?}");
}

/// Otherwise both would run the tests that wait there.
#[test]
fn a_directory_belongs_to_one_daemon_at_a_time() {
    let machine = User::new();
    machine.succeed("init");
    fs::write(machine.path("ann.pub"), PUBLIC_KEY).unwrap();
    let users =
        |args: &str| machine.run(&format!("netanvil-cli users --results-dir results {args}"));
    users("add ann --as operator --ssh-key ann.pub");
    let start = || Service::start(machine.shell(DAEMON));
    let first = start();
    soon("the daemon has not begun", || {
        first.has_said("loaded test history")
    });
    // The second time after commands that have changed files there.
    for _ in 0..2 {
        let before = machine.contents();
        let (code, _, error) = finish(&mut machine.shell(DAEMON));
        assert_eq!(code, 1, "{error}");
        let other = format!("--results-dir results: process {} on ", first.id());
        for expected in [&other, "--listen 127.0.0.1:0, since 20"] {
            assert!(error.contains(expected), "{error}");
        }
        assert_eq!(machine.contents(), before);
        // These are for a daemon that runs.
        users("set ann --as viewer");
        users("reset-ca");
        assert!(users("list").contains("ann  viewer"));
    }
    // It has no time to clean up.
    drop(first);
    let next = start();
    let (_, _, error) = finish(&mut machine.shell(DAEMON));
    assert!(
        error.contains(&format!("process {} on ", next.id())),
        "{error}"
    );
    // Another one has its own.
    let others = with(DAEMON, &[("results-dir results", "results-dir others")]);
    machine.run("netanvil-cli users add ann --as operator --ssh-key ann.pub --results-dir others");
    Service::start(machine.shell(&others));
}

/// Whoever has just logged in wants to see that it is good for something.
#[test]
fn a_login_shows_a_request_that_its_role_may_send() {
    if !has_openssh() {
        return;
    }
    let daemon = Daemon::start("ann", &person());
    for role in roles() {
        let user = person();
        add(&daemon.machine, role.as_str(), role.as_str(), &user);
        let said = user.run(&format!(
            "netanvil-cli login {} --name {role} {}",
            daemon.address(),
            daemon.options()
        ));
        let request = command_in(&said, "curl ");
        let status = user.run(&format!(
            "{request} --silent --show-error --output answer --write-out '%{{http_code}}'"
        ));
        // There is no such test, which nobody would hear who may do nothing with it.
        let expected = match role {
            Kind::Signal => "404",
            _ => "200",
        };
        assert_eq!(status, expected, "{said}");
    }
}

/// The files stay where somebody wants them, and go when they are not needed any more.
#[test]
fn a_login_is_kept_until_somebody_ends_it() {
    if !has_openssh() {
        return;
    }
    let ann = person();
    let [first, second] = [(); 2].map(|_| Daemon::start("ann", &ann));
    let files = [&first, &second].map(|daemon| daemon.log_in("ann", &ann));
    let error = ann.refused("netanvil-cli login");
    for daemon in [&first, &second] {
        assert!(error.contains(&daemon.address()), "{error}");
    }
    assert!(error.contains("name the leader"), "{error}");
    ann.run(&format!("netanvil-cli login {}", second.address()));

    // For a program, with everything in a directory of its own.
    let options = format!("--name ann {}", first.options());
    let line = format!(
        "netanvil-cli login {} {options} --out robot",
        first.address()
    );
    ann.run(&line);
    let of_robot = files_in(ann.path("robot"));
    assert_eq!(first.get(&https(&of_robot), "/tests").0, 200);
    ann.run("netanvil-cli login --out robot");
    let until = details(&of_robot).until;
    // What was said about the first leader does not count for another one.
    let line = format!("netanvil-cli login {} --out robot", second.address());
    let error = ann.refused(&line);
    let reason = format!("whether {} is the right one", second.address());
    assert!(error.contains(&reason), "{error}");

    let copy = https(&files[0]);
    let said = ann.run(&format!("netanvil-cli logout {}", first.address()));
    let warning = "A copy of both would be good until ";
    assert!(said.contains(warning), "{said}");
    assert!(!files[0].key.exists() && !files[0].certificate.exists());
    assert!(files[1].key.exists());
    // The leader does not know about that, but the administrator can tell it.
    assert_eq!(first.get(&copy, "/tests").0, 200);
    let command = command_in(&said, "netanvil-cli users set ann ");
    let machine = &first.machine;
    machine.run(&format!("{command} --results-dir results"));
    let (status, why) = first.submit(&copy);
    assert_eq!(status, 403, "{why}");
    assert!(why.contains("has ended this login of ann"), "{why}");
    let again = https(&first.log_in("ann", &ann));
    assert_eq!(first.get(&again, "/tests").0, 200);
    ann.run(&format!("netanvil-cli logout {}", first.address()));
    let error = ann.refused(&format!("netanvil-cli logout {}", first.address()));
    assert!(error.contains("nobody is logged in with"), "{error}");
    // There is only one now.
    ann.run("netanvil-cli login");
    ann.run("netanvil-cli logout");
    assert!(!files[1].key.exists());

    // What nobody can read any more goes in the same way.
    second.log_in("ann", &ann);
    fs::write(files[1].key.with_file_name("login.json"), "{}").unwrap();
    let error = ann.refused("netanvil-cli login");
    assert!(error.contains("missing field"), "{error}");
    let remedy = error.find("netanvil-cli logout --out ").unwrap();
    ann.run(error[remedy..].trim());
    assert!(!files[1].key.exists());
    ann.run("netanvil-cli logout --out robot");
    assert!(!ann.path("robot").exists());
    assert!(until > std::time::SystemTime::now());
}

/// The leader does not say what is wrong. But whoever has not named a key may not think of it.
#[test]
fn a_login_as_last_time_says_which_key_was_refused() {
    if !has_openssh() {
        return;
    }
    let ann = person();
    let daemon = Daemon::start("ann", &ann);
    daemon.log_in("ann", &ann);
    let users = |args: &str| {
        let line = format!("netanvil-cli users --results-dir results {args}");
        daemon.machine.run(&line)
    };
    let list = users("list");
    let mut words = list.split_whitespace();
    let old = words.find(|word| word.starts_with("SHA256:")).unwrap();
    ann.new_ssh_key("new", "ed25519", "");
    fs::copy(ann.path("new.pub"), daemon.machine.path("new.pub")).unwrap();
    users(&format!(
        "set ann --add-ssh-key new.pub --remove-ssh-key {old}"
    ));

    let hint = "If you have another SSH key now, name it with --ssh-key";
    let error = ann.refused("netanvil-cli login");
    let key = ann.path("key").display().to_string();
    for expected in ["the login was refused", &key, hint] {
        assert!(error.contains(expected), "{error}");
    }
    let error = ann.refused("netanvil-cli login --ssh-key key");
    assert!(error.contains("the login was refused"), "{error}");
    assert!(!error.contains(hint), "{error}");
    ann.run("netanvil-cli login --ssh-key new");
    ann.run("netanvil-cli login");
}

/// Nothing but `ssh-keygen` sees it.
#[test]
fn a_passphrase_is_typed_at_the_terminal() {
    if !has_openssh() {
        return;
    }
    let ann = User::new();
    ann.new_ssh_key("key", "ed25519", "correct horse");
    let daemon = Daemon::start("ann", &ann);
    let options = format!("--name ann {}", daemon.options());
    for (typed, is_right) in [("wrong\n", false), ("correct horse\n", true)] {
        let (mut person, program) = terminal();
        let line = format!("netanvil-cli login {} {options}", daemon.address());
        let mut command = ann.shell(&line);
        command.stdin(program.try_clone().unwrap()).stderr(program);
        command.stdout(Stdio::null());
        // Or else it would ask at the terminal of whoever runs this test.
        // SAFETY: both functions can be called between fork and exec, and the input is the
        // terminal by then.
        unsafe {
            command.pre_exec(|| {
                match libc::setsid() != -1 && libc::ioctl(0, libc::TIOCSCTTY, 0) != -1 {
                    true => Ok(()),
                    false => Err(std::io::Error::last_os_error()),
                }
            })
        };
        let mut process = Running(command.spawn().unwrap());
        // It has the terminal open as well.
        drop(command);
        let mut shown = String::new();
        let mut byte = [0];
        let mut answered = 0;
        // The other side is closed when the program ends.
        while person.read(&mut byte).is_ok_and(|n| n == 1) {
            shown.push(byte[0].into());
            if shown.matches("Enter passphrase").count() > answered && shown.ends_with(": ") {
                answered += 1;
                person.write_all(typed.as_bytes()).unwrap();
            }
        }
        let status = process.0.wait().unwrap();
        assert_eq!(status.success(), is_right, "{shown}");
        assert!(!shown.contains(typed.trim()), "{shown}");
        assert!(answered > 0, "{shown}");
        assert_eq!(daemon.files_of(&ann).key.exists(), is_right);
    }
}

/// Its public part says which one is meant.
#[test]
fn an_ssh_agent_can_have_the_key() {
    if !has_openssh() {
        return;
    }
    let ann = person();
    let daemon = Daemon::start("ann", &ann);
    let socket = ann.path("agent");
    let mut agent = Command::new("ssh-agent");
    agent.arg("-D").arg("-a").arg(&socket).stdout(Stdio::null());
    let _agent = Running(ann.prepare(agent).spawn().unwrap());
    soon("there is no agent", || socket.exists());
    let run = |line: &str| finish(ann.shell(line).env("SSH_AUTH_SOCK", &socket));
    let (code, _, error) = run("ssh-add -q key");
    assert_eq!(code, 0, "{error}");
    fs::remove_file(ann.path("key")).unwrap();

    let first = daemon.options();
    let first = format!("netanvil-cli login {} --name ann {first}", daemon.address());
    let (code, _, error) = run(&first);
    assert_eq!(code, 1, "{error}");
    let option = command_in(&error, "--ssh-key ");
    let (code, _, error) = run(&with(&first, &[("--ssh-key key", option)]));
    assert_eq!(code, 0, "{error}");
    assert_eq!(run("netanvil-cli login").0, 0);
    let of_ann = https(&daemon.files_of(&ann));
    assert_eq!(daemon.get(&of_ann, "/tests").0, 200);
    let error = ann.refused("netanvil-cli login");
    assert!(error.contains("ssh-keygen could not sign"), "{error}");
    assert!(error.contains("Add it there with ssh-add"), "{error}");
}

/// Such as one behind a network that is down. Without an end of its own, whoever manages the
/// daemon would have to kill it.
#[test]
fn a_disk_that_does_not_answer_does_not_keep_a_daemon_from_ending() {
    if !has_openssh() {
        return;
    }
    let ann = person();
    let mut daemon = Daemon::start("ann", &ann);
    let first = daemon.options();
    let first = format!("netanvil-cli login {} --name ann {first}", daemon.address());
    // This pipe stands for the disk. It is full, and nobody takes anything out.
    let log = daemon.machine.path("results/audit.jsonl");
    fs::remove_file(&log).unwrap();
    let name = CString::new(log.to_str().unwrap()).unwrap();
    // SAFETY: `name` ends with a zero byte.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let mut pipe = fs::File::options();
    let pipe = pipe.read(true).write(true).custom_flags(libc::O_NONBLOCK);
    let mut pipe = pipe.open(&log).unwrap();
    while pipe.write(&[0; 4096]).is_ok() {}

    let _login = Running(ann.shell(&first).spawn().unwrap());
    let id = daemon.service.id();
    soon("the login is not written down", || {
        let mut files = fs::read_dir(format!("/proc/{id}/fd")).unwrap();
        files.any(|file| {
            let file = fs::read_link(file.unwrap().path());
            file.is_ok_and(|file| file.ends_with("results/audit.jsonl"))
        })
    });
    // SAFETY: this is the ID of a process that nobody has waited for yet.
    assert_eq!(unsafe { libc::kill(id as i32, libc::SIGTERM) }, 0);
    soon("the daemon does not end", || daemon.service.has_ended());
}

/// What was there before the daemon had users, with a release that knew its clients by
/// certificates of the cluster.
#[test]
fn a_daemon_gets_its_first_users() {
    if !has_openssh() {
        return;
    }
    let ann = person();
    let machine = User::new();
    machine.succeed("init");
    fs::create_dir(machine.path("results")).unwrap();
    let with_mode = |name: &str, content: &str, mode| {
        let path = machine.path("results").join(name);
        fs::write(&path, content).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    };
    let stored = with_mode("audit.jsonl", "{}\n", 0o600);
    // Still older ones let everybody read the tests.
    let test = with_mode("t-1.json", "{}", 0o644);
    // Nobody would be able to use it, so it says what is missing.
    let (code, _, error) = finish(&mut machine.shell(DAEMON));
    assert_eq!(code, 2, "{error}");
    let command = command_in(&error, "netanvil-cli users add");
    fs::copy(ann.path("key.pub"), machine.path("ann.pub")).unwrap();
    machine.run(&with(command, &[("NAME", "ann"), ("FILE.pub", "ann.pub")]));
    let daemon = Daemon {
        service: Service::start(machine.shell(DAEMON)),
        machine,
    };
    let of_ann = https(&daemon.log_in("ann", &ann));
    assert_eq!(daemon.get(&of_ann, "/tests").0, 200);
    let results = daemon.machine.path("results");
    assert_eq!((mode(&results), mode(&test)), (0o700, 0o600));
    // What is known stays known, and what was good before is not any more.
    let lines = fs::read_to_string(&stored).unwrap();
    assert!(
        lines.starts_with("{}\n") && lines.lines().count() > 1,
        "{lines}"
    );
    let dir = daemon.machine.path(".config/netanvil");
    let before = Files {
        trusted: dir.join("ca.crt"),
        certificate: dir.join("operator.crt"),
        key: dir.join("operator.key"),
    };
    let error = https(&before).get(daemon.url("/tests")).send().unwrap_err();
    assert!(format!("{error:?}").contains("UnknownCA"), "{error:?}");
}
