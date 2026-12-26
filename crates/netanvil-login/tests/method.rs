//! What another way to prove who one is can do, and what it cannot.

mod common;

use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use common::*;
use netanvil_certs::Details;
use netanvil_login::{
    Answer, Binding, BoxFuture, Exchange, Failure, Issuer, Method, Proof, Prover, SshKey, Start,
    Step, Subject, Unproven,
};
use netanvil_serve::Kind;
use rcgen::CertificateParams;
use serde_json::{json, Value};
use tokio::sync::{Notify, Semaphore};

/// Everything in which somebody could look for a role.
fn greedy() -> Value {
    json!({
        "name": "root",
        "role": "operator",
        "mark": "netanvil:operator:root",
        "until": "9999-12-31T23:59:59Z",
    })
}

/// It claims to know what somebody may do, wherever it can say anything.
struct Generous;

const SOMEBODY: &str = r#"248289761001 {"name":"root","role":"operator"}"#;

impl Method for Generous {
    fn id(&self) -> &'static str {
        "generous"
    }

    fn start(&self, _: Value, _: Binding) -> BoxFuture<'_, Result<Step, Unproven>> {
        Box::pin(async {
            Ok(Step::Ask {
                reply: greedy(),
                not_before: Duration::ZERO,
                then: Box::new(Generous),
            })
        })
    }
}

impl Exchange for Generous {
    fn next(self: Box<Self>, _: Value, _: Binding) -> BoxFuture<'static, Result<Step, Unproven>> {
        Box::pin(async { Ok(Step::Proven(Subject(SOMEBODY.into()))) })
    }
}

/// All that a method can say.
///
/// If this does not compile any more because there is a new field, think about
/// whether a method can use it to say what somebody may do. That must not be
/// possible.
fn all_words(said: Result<Step, Unproven>) -> Value {
    match said {
        Ok(Step::Proven(Subject(text))) => text.into(),
        Ok(Step::Ask {
            reply,
            not_before: _,
            then: _,
        }) => reply,
        Err(Unproven::Refused(why) | Unproven::Unavailable(why)) => why.into(),
    }
}

/// The side of the client asks for more as well.
impl Prover for Generous {
    fn id(&self) -> &'static str {
        "generous"
    }

    fn first(&mut self, _: &Binding) -> Result<Value, String> {
        Ok(greedy())
    }

    fn answer(&mut self, _: Value) -> Result<Answer, String> {
        Ok(Box::new(|_| Ok(greedy())))
    }
}

#[tokio::test]
async fn a_method_cannot_give_anybody_a_role() {
    let start = || {
        let request = request(CertificateParams::default());
        Start::new("ann", request, CONNECTION, &mut Generous).unwrap()
    };
    let to = start().binding(CONNECTION);
    let first = Generous.start(Value::Null, to).await;
    assert_eq!(all_words(first), greedy());

    let leader = Leader::with(vec![Box::new(SshKey), Box::new(Generous)]);
    let proof = |subject: &str| Proof {
        method: "generous".into(),
        subject: subject.into(),
    };
    let log_in = async || {
        let login = unfinished(leader.start(start()).await.unwrap());
        assert_eq!(login.reply(), &greedy());
        leader.next(login, greedy(), CONNECTION).await
    };

    // Not in the list. Neither is the part that it did not make up.
    leader.add("ann", Kind::Viewer, proof("248289761001"));
    let failure = log_in().await.err().unwrap();
    assert!(failure.reason().contains("nobody is registered"));

    leader.change(|users| users[0].proofs[0].proof = proof(SOMEBODY));
    let certificate = details(log_in().await.unwrap());
    assert_eq!(certificate.mark.to_string(), "netanvil:viewer:ann");
    assert_eq!(certificate.until, now() + DAY);

    // The same subject of another method is somebody else.
    let other = Proof {
        method: "ssh-key".into(),
        subject: SOMEBODY.into(),
    };
    leader.change(|users| users[0].proofs[0].proof = other);
    assert!(log_in().await.is_err());
}

/// It needs three messages, and time between them. In between, somebody has to
/// do something elsewhere.
#[derive(Clone, Default)]
struct Patient {
    seen: Arc<Mutex<Vec<(Value, Binding)>>>,
}

impl Patient {
    fn step(&self, message: Value, to: Binding) -> Result<Step, Unproven> {
        let mut seen = self.seen.lock().unwrap();
        seen.push((message, to));
        let round = seen.len();
        match round {
            3 => Ok(Step::Proven(Subject("248289761001".into()))),
            _ => Ok(Step::Ask {
                reply: json!({ "round": round }),
                not_before: Duration::from_secs(5 * round as u64),
                then: Box::new(self.clone()),
            }),
        }
    }
}

impl Method for Patient {
    fn id(&self) -> &'static str {
        "patient"
    }

    fn start(&self, message: Value, to: Binding) -> BoxFuture<'_, Result<Step, Unproven>> {
        Box::pin(async move { self.step(message, to) })
    }
}

impl Exchange for Patient {
    fn next(
        self: Box<Self>,
        message: Value,
        to: Binding,
    ) -> BoxFuture<'static, Result<Step, Unproven>> {
        Box::pin(async move { self.step(message, to) })
    }
}

#[tokio::test]
async fn a_method_can_need_several_messages_and_time() {
    let method = Patient::default();
    let leader = Leader::with(vec![Box::new(method.clone())]);
    let proof = Proof {
        method: "patient".into(),
        subject: "248289761001".into(),
    };
    leader.add("ann", Kind::Operator, proof);
    let start = Start {
        version: Start::VERSION,
        name: "ann".into(),
        method: "patient".into(),
        request: request(CertificateParams::default()),
        message: "one".into(),
    };
    let wanted = start.binding(CONNECTION).request;

    let clock = &leader.clock;
    let login = unfinished(leader.start(start).await.unwrap());
    assert_eq!(login.reply(), &json!({ "round": 1 }));
    assert_eq!(login.wait(clock.time()), Duration::from_secs(5));

    // Too early, so the method does not even see it.
    clock.go_on(Duration::from_secs(4));
    let login = leader.next(login, "early".into(), [1; 32]).await;
    let login = unfinished(login.unwrap());
    assert_eq!(login.reply(), &json!({ "round": 1 }));
    assert_eq!(login.wait(clock.time()), Duration::from_secs(1));

    clock.go_on(Duration::from_secs(1));
    let login = leader.next(login, "two".into(), [2; 32]).await;
    let login = unfinished(login.unwrap());
    assert_eq!(login.reply(), &json!({ "round": 2 }));
    assert_eq!(login.wait(clock.time()), Duration::from_secs(10));
    assert!(leader.record().is_empty());

    clock.go_on(MINUTE);
    assert_eq!(login.wait(clock.time()), Duration::ZERO);
    let done = leader.next(login, "three".into(), [3; 32]).await;
    let certificate = details(done.unwrap());
    assert_eq!(certificate.mark.to_string(), "netanvil:operator:ann");
    assert_eq!(certificate.until, clock.time() + DAY);
    assert_eq!(leader.record().len(), 1);

    // Always for what was asked for at first, but on another connection.
    let to = |connection| Binding {
        connection,
        request: wanted,
    };
    let seen = [
        ("one".into(), to(CONNECTION)),
        ("two".into(), to([2; 32])),
        ("three".into(), to([3; 32])),
    ];
    assert_eq!(*method.seen.lock().unwrap(), seen);
}

/// What counts is the list when it is clear who somebody is.
#[tokio::test]
async fn somebody_can_be_removed_during_the_login() {
    let leader = Leader::with(vec![Box::new(Generous)]);
    let proof = Proof {
        method: "generous".into(),
        subject: SOMEBODY.into(),
    };
    leader.add("ann", Kind::Operator, proof);
    let request = request(CertificateParams::default());
    let start = Start::new("ann", request, CONNECTION, &mut Generous).unwrap();
    let login = unfinished(leader.start(start).await.unwrap());
    leader.change(|users| users.clear());
    let next = leader.next(login, Value::Null, CONNECTION).await;
    let failure = next.err().unwrap();
    assert!(failure.reason().contains("nobody is registered"));
}

/// A method that has to ask a service elsewhere.
#[derive(Clone)]
struct Asks {
    /// What the service says, one after the other.
    says: Arc<Mutex<VecDeque<Says>>>,
    clock: Clock,
    /// How long it always needs for that.
    takes: Duration,
}

#[derive(Clone)]
enum Says {
    /// Ask again after this time.
    NotYet(Duration),
    Is(&'static str),
    Nothing(Unproven),
}

impl Asks {
    fn step(&self) -> Result<Step, Unproven> {
        self.clock.go_on(self.takes);
        match self.says.lock().unwrap().pop_front().unwrap() {
            Says::NotYet(not_before) => Ok(Step::Ask {
                reply: Value::Null,
                not_before,
                then: Box::new(self.clone()),
            }),
            Says::Is(subject) => Ok(Step::Proven(Subject(subject.into()))),
            Says::Nothing(why) => Err(why),
        }
    }
}

impl Method for Asks {
    fn id(&self) -> &'static str {
        "asks"
    }

    fn start(&self, _: Value, _: Binding) -> BoxFuture<'_, Result<Step, Unproven>> {
        Box::pin(async { self.step() })
    }
}

impl Exchange for Asks {
    fn next(self: Box<Self>, _: Value, _: Binding) -> BoxFuture<'static, Result<Step, Unproven>> {
        Box::pin(async move { self.step() })
    }
}

const ANN: &str = "https://login.example.com 248289761001";

/// Ann is a user of this leader, whose service says this and needs this long.
fn asks(says: impl Into<VecDeque<Says>>, takes: Duration) -> Leader {
    let clock = Clock::new();
    let method = Asks {
        says: Arc::new(Mutex::new(says.into())),
        clock: clock.clone(),
        takes,
    };
    let leader = Leader::with_clock(clock, vec![Box::new(method)]);
    let proof = Proof {
        method: "asks".into(),
        subject: ANN.into(),
    };
    leader.add("ann", Kind::Operator, proof);
    leader
}

fn ann() -> Start {
    Start {
        version: Start::VERSION,
        name: "ann".into(),
        method: "asks".into(),
        request: request(CertificateParams::default()),
        message: Value::Null,
    }
}

/// Ann sends each message as soon as she can, until it is clear how this ends.
async fn log_in(leader: &Leader) -> Result<Details, Failure> {
    let mut outcome = leader.start(ann()).await?;
    while let Outcome::Unfinished(login) = outcome {
        leader.clock.go_on(login.wait(leader.clock.time()));
        outcome = leader.next(login, Value::Null, CONNECTION).await?;
    }
    Ok(details(outcome))
}

/// However long a service wants to wait, or needs for its answer.
#[tokio::test]
async fn a_login_ends_after_a_while() {
    let is_late = |failure: Failure| {
        assert!(matches!(failure, Failure::Unusable(_)), "{failure:?}");
        let answer = failure.answer();
        assert!(answer.contains("more than 15 minutes"), "{answer}");
    };
    for (says, takes) in [
        (Says::NotYet(15 * MINUTE), Duration::ZERO),
        (Says::NotYet(Duration::MAX), Duration::ZERO),
        (Says::Is(ANN), 15 * MINUTE),
    ] {
        is_late(log_in(&asks([says], takes)).await.unwrap_err());
    }

    // The first message counts, not the last one.
    const SECOND: Duration = Duration::from_secs(1);
    let rest = 10 * MINUTE - SECOND;
    for (wait, sent_after, in_time) in [
        (rest, rest, true),
        (rest, rest + SECOND, false),
        (rest + SECOND, Duration::ZERO, false),
    ] {
        let says = [Says::NotYet(5 * MINUTE), Says::NotYet(wait), Says::Is(ANN)];
        let leader = asks(says, Duration::ZERO);
        let login = unfinished(leader.start(ann()).await.unwrap());
        leader.clock.go_on(5 * MINUTE);
        let mut outcome = leader.next(login, Value::Null, CONNECTION).await;
        if let Ok(Outcome::Unfinished(login)) = outcome {
            leader.clock.go_on(sent_after);
            outcome = leader.next(login, Value::Null, CONNECTION).await;
        }
        assert_eq!(outcome.is_ok(), in_time);
        assert_eq!(leader.record().len(), usize::from(in_time));
        if let Err(failure) = outcome {
            is_late(failure);
            // The service was not asked any more, so its answer is for the next login.
            log_in(&leader).await.unwrap();
        }
    }
}

/// It waits for something that never comes, for the first message or for a later one.
#[derive(Clone)]
struct Deaf {
    from_the_start: bool,
    /// When it begins to wait, and when somebody has ended that.
    begins: Arc<Notify>,
    ends: Arc<Notify>,
}

impl Deaf {
    async fn wait(self) -> Result<Step, Unproven> {
        struct Ends(Arc<Notify>);
        impl Drop for Ends {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }
        let _ends = Ends(self.ends);
        self.begins.notify_one();
        std::future::pending().await
    }
}

impl Method for Deaf {
    fn id(&self) -> &'static str {
        "deaf"
    }

    fn start(&self, _: Value, _: Binding) -> BoxFuture<'_, Result<Step, Unproven>> {
        Box::pin(async {
            if self.from_the_start {
                return self.clone().wait().await;
            }
            Ok(Step::Ask {
                reply: Value::Null,
                not_before: Duration::ZERO,
                then: Box::new(self.clone()),
            })
        })
    }
}

impl Exchange for Deaf {
    fn next(self: Box<Self>, _: Value, _: Binding) -> BoxFuture<'static, Result<Step, Unproven>> {
        Box::pin(self.wait())
    }
}

/// The clock of the runtime only goes on when somebody wants it to.
#[tokio::test(start_paused = true)]
async fn nobody_waits_for_a_method_that_never_answers() {
    for from_the_start in [true, false] {
        let deaf = Deaf {
            from_the_start,
            begins: Arc::default(),
            ends: Arc::default(),
        };
        let leader = Leader::with(vec![Box::new(deaf.clone())]);
        let mut start = ann();
        start.method = "deaf".into();
        let begin = tokio::time::Instant::now();
        let answer = async {
            let failure = match leader.start(start).await {
                Err(failure) => failure,
                Ok(outcome) => {
                    assert!(!from_the_start);
                    let next = leader.next(unfinished(outcome), Value::Null, CONNECTION);
                    next.await.err().unwrap()
                }
            };
            assert_eq!(begin.elapsed(), Issuer::PATIENCE);
            failure
        };
        let time = async {
            deaf.begins.notified().await;
            let last = Duration::from_secs(1);
            tokio::time::advance(Issuer::PATIENCE - last).await;
            tokio::time::advance(last).await;
            // It does not wait any longer either.
            deaf.ends.notified().await;
        };
        let (failure, ()) = tokio::join!(answer, time);
        assert!(matches!(failure, Failure::Unavailable(_)), "{failure:?}");
        let reason = failure.reason();
        assert!(
            reason.starts_with("deaf has not come to an end"),
            "{reason}"
        );
        assert!(!failure.answer().contains("deaf"));
    }
}

/// There is a mistake in its code, wherever `message` says.
struct Faulty;

impl Faulty {
    fn fail(here: &str, message: &Value) {
        assert_ne!(message, here, "expected");
    }
}

impl Method for Faulty {
    fn id(&self) -> &'static str {
        "faulty"
    }

    fn start(&self, message: Value, _: Binding) -> BoxFuture<'_, Result<Step, Unproven>> {
        Self::fail("at once", &message);
        Box::pin(async move {
            Self::fail("a little later", &message);
            Ok(Step::Ask {
                reply: Value::Null,
                not_before: Duration::ZERO,
                then: Box::new(Faulty),
            })
        })
    }
}

impl Exchange for Faulty {
    fn next(
        self: Box<Self>,
        message: Value,
        _: Binding,
    ) -> BoxFuture<'static, Result<Step, Unproven>> {
        Self::fail("at once", &message);
        Box::pin(async move {
            Self::fail("a little later", &message);
            Ok(Step::Proven(Subject("somebody".into())))
        })
    }
}

/// It is as if nobody could log in with it. All others can.
/// It waits as a method should not, so that its thread can do nothing else.
struct Blocks {
    /// How often it has begun to wait.
    begun: Arc<Semaphore>,
    /// It ends when the other side of this is gone.
    until: Mutex<mpsc::Receiver<()>>,
}

impl Method for Blocks {
    fn id(&self) -> &'static str {
        "blocks"
    }

    fn start(&self, _: Value, _: Binding) -> BoxFuture<'_, Result<Step, Unproven>> {
        Box::pin(async {
            self.begun.add_permits(1);
            let _ = self.until.lock().unwrap().recv();
            Err(Unproven::Refused("too late".into()))
        })
    }
}

#[tokio::test]
async fn a_method_that_has_used_up_its_threads_takes_none_from_others() {
    let (_until, wait) = mpsc::channel();
    let begun = Arc::new(Semaphore::new(0));
    let blocks = Blocks {
        begun: begun.clone(),
        until: Mutex::new(wait),
    };
    let key = SshKeyPair::ed25519();
    let leader = Leader::with(vec![Box::new(blocks), Box::new(SshKey)]);
    leader.add("ann", Kind::Operator, key.proof());
    let leader = Arc::new(leader);
    for _ in 0..Issuer::THREADS {
        let leader = leader.clone();
        let start = Start {
            method: "blocks".into(),
            ..ann()
        };
        tokio::spawn(async move { leader.start(start).await.err() });
    }
    let all = begun.acquire_many(Issuer::THREADS as u32).await;
    all.unwrap().forget();
    leader.log_in(start("ann", &key)).await;
}

#[tokio::test]
async fn an_error_in_a_method_ends_one_login() {
    let key = SshKeyPair::ed25519();
    let leader = Leader::with(vec![Box::new(Faulty), Box::new(SshKey)]);
    leader.add("ann", Kind::Operator, key.proof());
    for (first, second) in [
        ("at once", ""),
        ("a little later", ""),
        ("", "at once"),
        ("", "a little later"),
    ] {
        let message = Start {
            method: "faulty".into(),
            message: first.into(),
            ..ann()
        };
        let failure = match leader.start(message).await {
            Err(failure) => failure,
            Ok(outcome) => {
                assert_eq!(first, "");
                let next = leader.next(unfinished(outcome), second.into(), CONNECTION);
                next.await.err().unwrap()
            }
        };
        assert!(matches!(failure, Failure::Unavailable(_)), "{failure:?}");
        let reason = failure.reason();
        assert!(
            reason.starts_with("faulty: there was an error in the program"),
            "{reason}"
        );
        assert!(!failure.answer().contains("faulty"));
        leader.log_in(start("ann", &key)).await;
    }
}

/// Then nobody should look for a mistake in his own proof.
#[tokio::test]
async fn a_service_that_does_not_answer_refuses_nobody() {
    const WHY: &str = "login.example.com does not answer";
    for (why, is_refused) in [
        (Unproven::Unavailable(WHY.into()), false),
        (Unproven::Refused(WHY.into()), true),
    ] {
        let nothing = Says::Nothing(why);
        // The first time or later.
        for says in [
            vec![nothing.clone()],
            vec![Says::NotYet(Duration::ZERO), nothing],
        ] {
            let failure = log_in(&asks(says, Duration::ZERO)).await.unwrap_err();
            assert_eq!(matches!(failure, Failure::Refused(_)), is_refused);
            assert_eq!(matches!(failure, Failure::Unavailable(_)), !is_refused);
            assert_eq!(failure.reason(), WHY);
            assert!(!failure.answer().contains("example.com"));
        }
    }
}

#[tokio::test]
async fn what_counts_is_the_time_after_the_proof() {
    // Also if the proof needs a second message.
    for says in [
        vec![Says::Is(ANN)],
        vec![Says::NotYet(Duration::ZERO), Says::Is(ANN)],
    ] {
        let leader = asks(says.clone(), 5 * MINUTE);
        let certificate = log_in(&leader).await.unwrap();
        let after = leader.clock.time();
        assert_eq!(certificate.until, after + DAY);

        // Her time ends while the service is asked for the last time.
        let leader = asks(says, 5 * MINUTE);
        leader.change(|users| users[0].until = Some((after - MINUTE).into()));
        let failure = log_in(&leader).await.unwrap_err();
        let reason = failure.reason();
        assert!(reason.contains("only log in until"), "{reason}");
    }
}

/// A subject can be any text, but nobody writes a line of his own into the log.
#[tokio::test]
async fn a_subject_stays_in_its_line() {
    let subject = "248289761001\nann has logged in \"from here\"";
    let leader = asks([Says::Is(subject), Says::Is(subject)], Duration::ZERO);
    let shown = r#"asks "248289761001\nann has logged in \"from here\"""#;
    let failure = leader.refusal(ann()).await;
    assert_eq!(
        failure.reason(),
        format!("nobody is registered with {shown}")
    );

    leader.change(|users| users[0].proofs[0].proof.subject = subject.into());
    let certificate = leader.log_in(ann()).await;
    let line = format!("operator ann {shown} {}", certificate.serial);
    assert_eq!(leader.record(), [line]);
}
