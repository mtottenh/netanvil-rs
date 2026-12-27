//! People log in at a leader and use it, over real connections.

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use common::{Parts, Signs, SshKeyPair};
use netanvil_certs::testing::Machine;
use netanvil_certs::{
    ClientFiles, Details, Files, Fingerprint, LeaderCa, LoginDir, NewKey, UserCa, Visitor,
};
use netanvil_login::{
    Answer, Binding, BoxFuture, Entrance, Exchange, Leader, Method, Proof, Prover, SshKey, Step,
    Subject, Unproven, User, Users,
};
use netanvil_serve::{route, Access, Audit, Kind, Permission, Port, Routes, Service};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use rustls::{ClientConnection, StreamOwned};
use serde_json::{json, Value};
use tokio::io::copy_bidirectional;
use tokio::net::TcpListener;
use tokio::runtime::Handle;

/// A bound for the test, and nothing that it measures.
const PATIENCE: Duration = Duration::from_secs(60);

/// Says that it is there.
#[utoipa::path(get, path = "/tests", responses((status = 200)))]
async fn tests() -> &'static str {
    "ok"
}

/// Says that it is there.
#[utoipa::path(post, path = "/tests", responses((status = 200)))]
async fn submit() -> &'static str {
    "ok"
}

/// Says that it is there.
#[utoipa::path(post, path = "/stop", responses((status = 200)))]
async fn stop() -> &'static str {
    "ok"
}
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

type Stream = StreamOwned<ClientConnection, TcpStream>;

/// The machine of a leader at which people log in.
struct Daemon {
    machine: Machine,
    tmp: tempfile::TempDir,
    entrance: Arc<Entrance>,
    addr: SocketAddr,
}

impl Daemon {
    fn new() -> Self {
        Self::with(vec![Box::new(SshKey)])
    }

    /// Has to be called in a runtime with several threads, as the clients of these tests keep one.
    fn with(methods: Vec<Box<dyn Method>>) -> Self {
        let machine = Machine::new();
        let tmp = tempfile::tempdir().unwrap();
        let [list, ca, audit] =
            ["users.json", "user-ca", "audit.jsonl"].map(|name| tmp.path().join(name));
        Users::change(&list, || machine.now(), |_| Ok(())).unwrap();
        let audit = Audit::to(audit).unwrap();
        let files = machine.dir().files(Kind::Server);
        let entrance = Entrance::new(&files, &list, &ca, methods, audit.clone(), machine.clock());
        let entrance = entrance.unwrap();
        let access = Access {
            tls: entrance.clone(),
            allowed_hosts: Vec::new(),
        };
        let mut service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
        service.set_audit(audit);
        service.set_door(entrance.clone());
        let addr = service.local_addr().unwrap();
        let routes = Routes::default()
            .add(Permission::ReadTests, route!(tests))
            .add(Permission::SubmitTest, route!(submit))
            .add(Permission::ControlAnyTest, route!(stop));
        tokio::spawn(service.serve(routes));
        Self {
            machine,
            tmp,
            entrance,
            addr,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn change(&self, change: impl FnOnce(&mut Vec<User>)) {
        let now = || self.machine.now();
        let changed = Users::change(&self.path("users.json"), now, |users| {
            change(users);
            Ok(())
        });
        changed.unwrap();
    }

    fn add(&self, name: &str, role: Kind, proof: Proof) {
        let user = User::new(name.parse().unwrap(), role, proof, self.machine.now()).unwrap();
        self.change(|users| users.push(user));
    }

    fn leader(&self) -> Leader {
        Leader::parse(&self.addr.to_string(), 0).unwrap()
    }

    fn visitor(&self) -> Visitor {
        let ca = fs::read(self.machine.dir().trusted()).unwrap();
        let ca = CertificateDer::from_pem_slice(&ca).unwrap();
        let ca = LeaderCa::Fingerprint(Fingerprint::of(&ca));
        Visitor::new(ca, self.machine.clock())
    }

    /// Log in, and get what is stored then.
    async fn log_in(&self, name: &str, prover: &mut dyn Prover) -> Result<Files, String> {
        let (key, visitor) = (NewKey::new().unwrap(), self.visitor());
        let request = key.request().unwrap();
        let certificate = self
            .leader()
            .log_in(&visitor, name, request, prover)
            .await
            .map_err(|error| error.why)?;
        let dir = LoginDir::at(self.path(&format!("login-{name}")));
        dir.store(key, &certificate, &visitor.ca(), String::new())
            .unwrap();
        Ok(dir.files())
    }

    async fn log_in_with_key(&self, name: &str, key: &SshKeyPair) -> Result<Files, String> {
        self.log_in(name, &mut Signs(key, Parts::default())).await
    }

    /// A new connection of somebody with these files.
    fn connect(&self, files: &Files, kind: Kind) -> Stream {
        let client = self.client(files, kind);
        netanvil_certs::testing::connect(&self.addr.to_string(), &*client, PATIENCE)
    }

    fn client(&self, files: &Files, kind: Kind) -> Arc<ClientFiles> {
        files
            .client(kind, Kind::Server, self.machine.clock())
            .unwrap()
    }

    /// The lines of the audit log.
    fn audit(&self) -> Vec<Value> {
        let audit = fs::read_to_string(self.path("audit.jsonl")).unwrap();
        audit
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

fn details(files: &Files) -> Details {
    Details::from_pem(&fs::read(&files.certificate).unwrap()).unwrap()
}

/// The status and the body of the answer to a request on a connection that stays open.
fn ask(stream: &mut Stream, method: &str, path: &str) -> (u16, String) {
    let head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    let mut answer = Vec::new();
    while !answer.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        answer.push(byte[0]);
    }
    let head = String::from_utf8(answer).unwrap().to_lowercase();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "));
    let mut body = vec![0; length.unwrap().parse().unwrap()];
    stream.read_exact(&mut body).unwrap();
    (status, String::from_utf8(body).unwrap())
}

fn get(stream: &mut Stream) -> (u16, String) {
    ask(stream, "GET", "/tests")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whoever_is_in_the_list_can_log_in_and_use_the_leader() {
    let daemon = Daemon::new();
    let (ann, bob) = (SshKeyPair::ed25519(), SshKeyPair::p256());
    daemon.add("ann", Kind::Viewer, ann.proof());
    daemon.add("bob", Kind::Operator, bob.proof());
    for (name, key, kind, status) in [
        ("ann", &ann, Kind::Viewer, 403),
        ("bob", &bob, Kind::Operator, 200),
    ] {
        // It counts at once, although nobody has read the list since the start.
        let files = daemon.log_in_with_key(name, key).await.unwrap();
        let mut stream = daemon.connect(&files, kind);
        assert_eq!(get(&mut stream), (200, "ok".into()));
        assert_eq!(ask(&mut stream, "POST", "/stop").0, status);
        let certificate = details(&files);
        assert_eq!(
            certificate.mark.to_string(),
            format!("netanvil:{kind}:{name}")
        );

        let user = certificate.login.unwrap().user.to_string();
        let line = daemon
            .audit()
            .into_iter()
            .rev()
            .find(|l| l["proof"] != Value::Null);
        let line = line.unwrap();
        for (field, expected) in [
            ("name", json!(name)),
            ("kind", json!(kind.as_str())),
            ("user", json!(user)),
            ("serial", json!(certificate.serial.to_string())),
            (
                "proof",
                json!({"method": "ssh-key", "subject": key.proof().subject}),
            ),
            ("status", json!(200)),
        ] {
            assert_eq!(line[field], expected, "{line}");
        }
        // The record of what he does names the same person.
        let last = daemon.audit().pop().unwrap();
        assert_eq!(
            (&last["path"], &last["user"]),
            (&json!("/stop"), &json!(user))
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_certificate_of_the_cluster_is_worth_nothing_here() {
    let daemon = Daemon::new();
    for kind in [Kind::Operator, Kind::Submitter, Kind::Metrics] {
        let files = daemon.machine.dir().files(kind);
        let mut stream = daemon.connect(&files, kind);
        let request = b"GET /tests HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let _ = stream.write_all(request);
        let mut answer = Vec::new();
        let error = stream.read_to_end(&mut answer).unwrap_err().to_string();
        assert!(error.contains("UnknownCA"), "{error}");
        assert_eq!(answer, b"");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whoever_cannot_prove_it_does_not_get_in() {
    let daemon = Daemon::new();
    let [ann, eve] = [(); 2].map(|()| SshKeyPair::ed25519());
    daemon.add("ann", Kind::Operator, ann.proof());
    let mut answers = Vec::new();
    for (name, key) in [("ann", &eve), ("eve", &eve), ("eve", &ann)] {
        answers.push(daemon.log_in_with_key(name, key).await.unwrap_err());
    }
    assert!(answers[0].contains("the login was refused"), "{answers:?}");
    assert!(answers.iter().all(|answer| *answer == answers[0]));
    // The log says more.
    let line = &daemon.audit()[0];
    assert_eq!(line["status"], 403);
    let error = line["error"].as_str().unwrap();
    assert!(error.contains("nobody is registered with"), "{line}");
    assert!(error.contains(&eve.proof().subject), "{line}");
}

/// On a connection that stays open, and by somebody whose certificate is still valid. Nor does
/// it help when the change is undone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whoever_is_not_in_the_list_any_more_can_do_nothing() {
    type Change<'a> = &'a dyn Fn(&mut Vec<User>);
    let daemon = Daemon::new();
    let (key, second) = (SshKeyPair::ed25519(), SshKeyPair::ed25519());
    let now = daemon.machine.now();
    let ann = |users: &mut Vec<User>| {
        let name = "ann".parse().unwrap();
        *users = vec![User::new(name, Kind::Operator, key.proof(), now).unwrap()];
    };
    daemon.change(ann);
    let only = |users: &mut Vec<User>, key: &SshKeyPair| {
        users[0].proofs.clear();
        users[0].add(key.proof()).unwrap();
    };
    let over = Some("has ended this login of ann. To log in again: netanvil-cli login");
    let gone = Some("ann was removed");
    let changes: [[(Change, Option<&str>); 2]; 8] = [
        [(&|users| users.clear(), gone), (&ann, gone)],
        // With the same key, but this is somebody else.
        [(&ann, gone), (&ann, gone)],
        [
            (
                &|users| users[0].role = Kind::Viewer,
                Some("is now viewer ann. To log in again: "),
            ),
            (&|users| users[0].role = Kind::Operator, over),
        ],
        [
            (
                &|users| users[0].name = "eve".parse().unwrap(),
                Some("is now operator eve"),
            ),
            (&|users| users[0].name = "ann".parse().unwrap(), over),
        ],
        [
            (&|users| only(users, &second), over),
            (&|users| only(users, &key), over),
        ],
        [
            (
                &|users| users[0].until = Some(now.into()),
                Some("only log in until"),
            ),
            (&|users| users[0].until = None, over),
        ],
        // None of these ends anything.
        [
            (&|users| users[0].add(second.proof()).unwrap(), None),
            (&|users| drop(users[0].proofs.pop()), None),
        ],
        [
            (&|users| users[0].until = Some((now + 2 * DAY).into()), None),
            (&|users| users[0].until = Some((now + DAY).into()), None),
        ],
    ];
    for steps in changes {
        let files = daemon.log_in_with_key("ann", &key).await.unwrap();
        let connect = || daemon.connect(&files, Kind::Operator);
        let mut stream = connect();
        assert_eq!(get(&mut stream).0, 200);
        for (change, reason) in steps {
            daemon.change(change);
            assert_eq!(daemon.entrance.refresh().len(), 1);
            let (status, answer) = get(&mut stream);
            let expected = reason.map_or(200, |_| 403);
            assert_eq!(status, expected, "{answer}");
            assert!(answer.contains(reason.unwrap_or("ok")), "{answer}");
            if reason.is_some() {
                // A refusal ends a connection.
                stream = connect();
            }
        }
    }

    // And at last, the certificate ends.
    let files = daemon.log_in_with_key("ann", &key).await.unwrap();
    let mut stream = daemon.connect(&files, Kind::Operator);
    assert_eq!(get(&mut stream).0, 200);
    daemon.machine.wait(DAY + Duration::from_secs(1));
    let (status, answer) = get(&mut stream);
    assert_eq!(status, 403);
    assert!(answer.contains("was valid until"), "{answer}");
    assert!(answer.contains("netanvil-cli login"), "{answer}");
}

/// The daemon looks at the list every few seconds. A test that comes before that would run
/// without its owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nobody_submits_a_test_after_he_was_removed() {
    let daemon = Daemon::new();
    let key = SshKeyPair::ed25519();
    type Change = fn(&mut Vec<User>);
    let changes: [(Change, &str); 2] = [
        (|users| users.clear(), "ann was removed"),
        (|users| users[0].role = Kind::Viewer, "is now viewer ann"),
    ];
    for (change, reason) in changes {
        daemon.change(|users| users.clear());
        daemon.add("ann", Kind::Operator, key.proof());
        let files = daemon.log_in_with_key("ann", &key).await.unwrap();
        let mut stream = daemon.connect(&files, Kind::Operator);
        assert_eq!(ask(&mut stream, "POST", "/tests").0, 200);
        daemon.change(change);
        // Nobody has noticed it yet.
        assert_eq!(get(&mut stream).0, 200);
        assert_eq!(ask(&mut stream, "POST", "/stop").0, 200);
        let (status, answer) = ask(&mut stream, "POST", "/tests");
        assert_eq!(status, 403, "{answer}");
        assert!(answer.contains(reason), "{answer}");
        // Now somebody has.
        let mut stream = daemon.connect(&files, Kind::Operator);
        assert_eq!(get(&mut stream).0, 403);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_proper_list_nobody_can_do_anything() {
    let daemon = Daemon::new();
    let key = SshKeyPair::ed25519();
    daemon.add("ann", Kind::Operator, key.proof());
    let good = fs::read(daemon.path("users.json")).unwrap();
    for damaged in [Some(&good[..good.len() / 2]), None] {
        let files = daemon.log_in_with_key("ann", &key).await.unwrap();
        let mut stream = daemon.connect(&files, Kind::Operator);
        assert_eq!(get(&mut stream).0, 200);
        fs::remove_file(daemon.path("users.json")).unwrap_or_default();
        if let Some(damaged) = damaged {
            fs::write(daemon.path("users.json"), damaged).unwrap();
        }
        let notices = daemon.entrance.refresh();
        let text = &notices[0].text;
        assert!(text.contains("users.json"), "{text}");
        assert!(text.contains("nobody can use this leader"), "{text}");
        // Said once, not every ten seconds.
        assert_eq!(daemon.entrance.refresh(), []);
        let (status, answer) = get(&mut stream);
        assert_eq!(status, 503, "{answer}");
        assert!(!answer.contains("users.json"), "{answer}");
        let error = daemon.log_in_with_key("ann", &key).await.unwrap_err();
        assert!(error.contains("nobody can log in like this"), "{error}");
        daemon.machine.wait(DAY);
        assert_eq!(daemon.entrance.refresh().len(), 1);
        fs::write(daemon.path("users.json"), &good).unwrap();
        daemon.entrance.refresh();
    }
}

/// And nobody can log in at a leader that cannot start.
#[tokio::test]
async fn a_leader_does_not_start_without_a_list() {
    let machine = Machine::new();
    let tmp = tempfile::tempdir().unwrap();
    let [list, ca] = ["users.json", "user-ca"].map(|name| tmp.path().join(name));
    let new = || {
        let files = machine.dir().files(Kind::Server);
        let methods: Vec<Box<dyn Method>> = vec![Box::new(SshKey)];
        Entrance::new(
            &files,
            &list,
            &ca,
            methods,
            Audit::default(),
            machine.clock(),
        )
    };
    let error = new().err().unwrap().to_string();
    assert!(error.contains("users.json"), "{error}");
    fs::write(&list, "[]").unwrap();
    assert!(new().is_err());
    fs::remove_file(&list).unwrap();
    Users::change(&list, SystemTime::now, |_| Ok(())).unwrap();
    new().unwrap();
    assert!(ca.join("ca.key").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_that_is_not_on_the_disk_does_not_happen() {
    let daemon = Daemon::new();
    let key = SshKeyPair::ed25519();
    daemon.add("ann", Kind::Operator, key.proof());
    let audit = daemon.path("audit.jsonl");
    fs::remove_file(&audit).unwrap();
    fs::create_dir(&audit).unwrap();
    let error = daemon.log_in_with_key("ann", &key).await.unwrap_err();
    assert!(error.contains("nobody can log in like this"), "{error}");
    fs::remove_dir(&audit).unwrap();
    daemon.log_in_with_key("ann", &key).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_ca_ends_all_logins() {
    let daemon = Daemon::new();
    let key = SshKeyPair::ed25519();
    daemon.add("ann", Kind::Operator, key.proof());
    let files = daemon.log_in_with_key("ann", &key).await.unwrap();
    let mut stream = daemon.connect(&files, Kind::Operator);
    assert_eq!(get(&mut stream).0, 200);
    UserCa::reset(&daemon.path("user-ca"), daemon.machine.now()).unwrap();
    daemon.entrance.refresh();
    let (status, answer) = get(&mut stream);
    assert_eq!(status, 403, "{answer}");
    // Whoever logs in gets a certificate of the new one, without a restart.
    let files = daemon.log_in_with_key("ann", &key).await.unwrap();
    assert_eq!(get(&mut daemon.connect(&files, Kind::Operator)).0, 200);
}

/// It needs a second message, and maybe it never answers.
struct Slow {
    /// Nobody can read this until it does.
    until: Option<&'static RwLock<()>>,
}

const SLOW: &str = "slow";

impl Method for Slow {
    fn id(&self) -> &'static str {
        SLOW
    }

    fn start(&self, message: Value, _: Binding) -> BoxFuture<'_, Result<Step, Unproven>> {
        Box::pin(async move {
            match (self.until, message.as_str()) {
                (Some(_), Some("wait")) => std::future::pending().await,
                // Not as it should be: the thread cannot do anything else.
                (Some(until), _) => drop(until.read()),
                (None, _) => {}
            }
            Ok(Step::Ask {
                reply: json!({ "do": message }),
                not_before: Duration::from_secs(1),
                then: Box::new(Then),
            })
        })
    }
}

struct Then;

impl Exchange for Then {
    fn next(
        self: Box<Self>,
        message: Value,
        _: Binding,
    ) -> BoxFuture<'static, Result<Step, Unproven>> {
        let subject = message.as_str().unwrap_or_default().to_string();
        Box::pin(async { Ok(Step::Proven(Subject(subject))) })
    }
}

/// The client for that. It has seen this.
struct SlowProver {
    first: &'static str,
    seen: Vec<Value>,
}

impl SlowProver {
    fn new(first: &'static str) -> Self {
        let seen = Vec::new();
        Self { first, seen }
    }
}

impl Prover for SlowProver {
    fn id(&self) -> &'static str {
        SLOW
    }

    fn first(&mut self, _: &Binding) -> Result<Value, String> {
        Ok(self.first.into())
    }

    fn answer(&mut self, reply: Value) -> Result<Answer, String> {
        self.seen.push(reply);
        Ok(Box::new(|_| Ok("ann of the company".into())))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_can_need_several_connections() {
    let daemon = Daemon::with(vec![Box::new(SshKey), Box::new(Slow { until: None })]);
    let proof = Proof {
        method: SLOW.into(),
        subject: "ann of the company".into(),
    };
    daemon.add("ann", Kind::Viewer, proof);
    let mut prover = SlowProver::new("something");
    let files = daemon.log_in("ann", &mut prover).await.unwrap();
    assert_eq!(prover.seen, [json!({ "do": "something" })]);
    assert_eq!(get(&mut daemon.connect(&files, Kind::Viewer)).0, 200);
}

/// Its reply is longer than anybody needs.
struct Talkative;

impl Method for Talkative {
    fn id(&self) -> &'static str {
        SLOW
    }

    fn start(&self, _: Value, _: Binding) -> BoxFuture<'_, Result<Step, Unproven>> {
        Box::pin(async {
            Ok(Step::Ask {
                reply: "word ".repeat(20_000).into(),
                not_before: Duration::ZERO,
                then: Box::new(Then),
            })
        })
    }
}

/// There is a mistake in its code.
struct Faulty;

impl Method for Faulty {
    fn id(&self) -> &'static str {
        SLOW
    }

    fn start(&self, _: Value, _: Binding) -> BoxFuture<'_, Result<Step, Unproven>> {
        panic!("expected")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_in_a_method_is_an_answer_and_a_line_in_the_log() {
    let daemon = Daemon::with(vec![Box::new(Faulty), Box::new(SshKey)]);
    let key = SshKeyPair::ed25519();
    daemon.add("ann", Kind::Viewer, key.proof());
    let mut prover = SlowProver::new("something");
    let error = daemon.log_in("eve", &mut prover).await.unwrap_err();
    assert!(error.contains("nobody can log in like this"), "{error}");
    let line = daemon.audit().pop().unwrap();
    assert_eq!(line["status"], 503, "{line}");
    let why = "slow: there was an error in the program, which the log describes";
    assert_eq!(line["error"], why);
    // All others still can.
    let files = daemon.log_in_with_key("ann", &key).await.unwrap();
    assert_eq!(get(&mut daemon.connect(&files, Kind::Viewer)).0, 200);
}

/// Whoever controls a leader could fill the memory of those who log in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_only_takes_so_much_from_a_leader() {
    let daemon = Daemon::with(vec![Box::new(Talkative)]);
    let mut prover = SlowProver::new("something");
    let error = daemon.log_in("ann", &mut prover).await.unwrap_err();
    assert!(error.ends_with(" is too long"), "{error}");
    assert!(prover.seen.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::await_holding_lock,
    reason = "only the threads of the method wait for it"
)]
async fn a_method_that_hangs_keeps_nobody_else_waiting() {
    static UNTIL: RwLock<()> = RwLock::new(());
    // To the end of this test, when all threads have to end as well.
    let _hanging = UNTIL.write().unwrap();
    let slow = Slow {
        until: Some(&UNTIL),
    };
    let daemon = Daemon::with(vec![Box::new(SshKey), Box::new(slow)]);
    let key = SshKeyPair::ed25519();
    daemon.add("ann", Kind::Viewer, key.proof());
    // Each time more than there are threads for everybody.
    let hanging: Vec<_> = ["wait", "block"]
        .into_iter()
        .cycle()
        .take(8)
        .map(|first| {
            let (leader, visitor) = (daemon.leader(), daemon.visitor());
            let request = NewKey::new().unwrap().request().unwrap();
            // A prover stays on its thread.
            let runtime = Handle::current();
            std::thread::spawn(move || {
                let mut prover = SlowProver::new(first);
                runtime.block_on(leader.log_in(&visitor, "eve", request, &mut prover))
            })
        })
        .collect();
    let files = daemon.log_in_with_key("ann", &key).await.unwrap();
    assert_eq!(get(&mut daemon.connect(&files, Kind::Viewer)).0, 200);
    for hanging in hanging {
        let error = hanging.join().unwrap().unwrap_err();
        let expected = "nobody can log in like this";
        assert!(error.why.contains(expected), "{error:?}");
        // Another proof would not help.
        assert!(!error.is_refused, "{error:?}");
    }
}

/// A pipe that nobody reads. Whoever wants to write waits, but not after the end of the test: the
/// runtime could not end either.
struct Pipe(PathBuf);

impl Pipe {
    fn new(path: PathBuf) -> Self {
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: `name` ends with a zero byte.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        Self(path)
    }

    /// It is open for writing as well, so that there is never an end.
    fn open(&self) -> fs::File {
        let both = fs::File::options().read(true).write(true).open(&self.0);
        both.unwrap()
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        // It stays open, as somebody may only be about to write.
        std::mem::forget(self.open());
        fs::remove_file(&self.0).unwrap();
    }
}

/// The disk hangs when a login is written down: here because nobody reads from a pipe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_that_waits_for_the_disk_delays_nobody_else() {
    let daemon = Daemon::new();
    let key = SshKeyPair::ed25519();
    daemon.add("ann", Kind::Viewer, key.proof());
    let files = daemon.log_in_with_key("ann", &key).await.unwrap();
    fs::remove_file(daemon.path("audit.jsonl")).unwrap();
    let audit = Pipe::new(daemon.path("audit.jsonl"));
    // More than there are threads for everybody, and than can use the disk.
    let key = Arc::new(key);
    let waiting: Vec<_> = (0..8)
        .map(|_| {
            let (leader, visitor, key) = (daemon.leader(), daemon.visitor(), key.clone());
            let request = NewKey::new().unwrap().request().unwrap();
            let runtime = Handle::current();
            std::thread::spawn(move || {
                let mut prover = Signs(&key, Parts::default());
                runtime.block_on(leader.log_in(&visitor, "ann", request, &mut prover))
            })
        })
        .collect();
    let mut stream = daemon.connect(&files, Kind::Viewer);
    for _ in 0..100 {
        assert_eq!(get(&mut stream).0, 200);
        tokio::task::yield_now().await;
    }
    assert!(waiting.iter().all(|login| !login.is_finished()));
    // Now the pipe is read until nobody has anything to write any more.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader = {
        let (stop, mut pipe) = (stop.clone(), audit.open());
        std::thread::spawn(move || {
            let mut all = Vec::new();
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let mut part = [0; 4096];
                let read = pipe.read(&mut part).unwrap();
                all.extend_from_slice(&part[..read]);
            }
            all
        })
    };
    for login in waiting {
        // A pipe cannot be written to a disk.
        assert!(login.join().unwrap().is_err());
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    audit.open().write_all(b"\n").unwrap();
    reader.join().unwrap();
}

/// It is as with a leader to which more strangers connect than it has time for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_goes_on_when_connections_are_closed_or_ignored() {
    let daemon = Daemon::new();
    let key = SshKeyPair::ed25519();
    daemon.add("ann", Kind::Viewer, key.proof());
    let way = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let leader = Leader::parse(&way.local_addr().unwrap().to_string(), 0).unwrap();
    let addr = daemon.addr;
    tokio::spawn(async move {
        drop(way.accept().await.unwrap());
        let _ignored = way.accept().await.unwrap();
        let (mut third, _) = way.accept().await.unwrap();
        let mut leader = tokio::net::TcpStream::connect(addr).await.unwrap();
        copy_bidirectional(&mut third, &mut leader).await
    });
    let request = NewKey::new().unwrap().request().unwrap();
    let (visitor, mut prover) = (daemon.visitor(), Signs(&key, Parts::default()));
    let login = leader.log_in(&visitor, "ann", request, &mut prover);
    login.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_hears_why_it_cannot_log_in() {
    let daemon = Daemon::new();
    let key = SshKeyPair::ed25519();
    let request = || NewKey::new().unwrap().request().unwrap();
    let log_in = async |leader: &Leader, visitor: &Visitor| {
        let mut prover = Signs(&key, Parts::default());
        let result = leader.log_in(visitor, "ann", request(), &mut prover).await;
        result.unwrap_err().why
    };

    // An agent of the same cluster, and a test that somebody runs.
    for (port, kind, reason) in [
        (Port::Agent, Kind::Agent, "its certificate is of kind agent"),
        (Port::Test, Kind::Server, "else than a leader daemon"),
    ] {
        let access = daemon.machine.access(kind);
        let service = Service::bind(port, "127.0.0.1:0", access).unwrap();
        let addr = service.local_addr().unwrap().to_string();
        tokio::spawn(service.serve(Routes::default()));
        let leader = Leader::parse(&addr, 0).unwrap();
        let error = log_in(&leader, &daemon.visitor()).await;
        assert!(error.contains(&addr) && error.contains(reason), "{error}");
        // Also if he has the CA.
        let ca = LeaderCa::read(&daemon.machine.dir().trusted()).unwrap();
        let visitor = Visitor::new(ca, daemon.machine.clock());
        let error = log_in(&leader, &visitor).await;
        assert!(error.contains(reason), "{error}");
    }

    let other = Visitor::new(
        LeaderCa::Fingerprint(Fingerprint::of(b"another CA")),
        daemon.machine.clock(),
    );
    let error = log_in(&daemon.leader(), &other).await;
    assert!(error.contains("no CA with the fingerprint"), "{error}");

    // Something that does not know TLS, and nothing at all.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let plain = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
            .unwrap();
    });
    let leader = Leader::parse(&addr, 0).unwrap();
    let error = log_in(&leader, &daemon.visitor()).await;
    assert!(error.contains("does not use TLS"), "{error}");
    plain.join().unwrap();
    let error = log_in(&leader, &daemon.visitor()).await;
    assert!(error.contains("nothing listens there"), "{error}");
}
