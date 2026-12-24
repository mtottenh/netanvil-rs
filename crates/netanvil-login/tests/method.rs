//! What another way to prove who one is can do, and what it cannot.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use netanvil_login::{
    Binding, BoxFuture, Exchange, Method, Proof, Prover, Refused, SshKey, Start, Step, Subject,
};
use netanvil_serve::Kind;
use rcgen::CertificateParams;
use serde_json::{json, Value};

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

    fn start(&self, _: Value, _: Binding) -> BoxFuture<'_, Result<Step, Refused>> {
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
    fn next(self: Box<Self>, _: Value, _: Binding) -> BoxFuture<'static, Result<Step, Refused>> {
        Box::pin(async { Ok(Step::Proven(Subject(SOMEBODY.into()))) })
    }
}

/// All that a method can say.
///
/// If this does not compile any more because there is a new field, think about
/// whether a method can use it to say what somebody may do. That must not be
/// possible.
fn all_words(step: Step) -> Option<Value> {
    match step {
        Step::Proven(Subject(text)) => Some(text.into()),
        Step::Ask {
            reply,
            not_before: _,
            then: _,
        } => Some(reply),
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

    fn answer(&mut self, _: Value, _: &Binding) -> Result<Value, String> {
        Ok(greedy())
    }
}

#[tokio::test]
async fn a_method_cannot_give_anybody_a_role() {
    let start = || {
        let request = request(CertificateParams::default());
        Start::new("ann", request, CONNECTION, &mut Generous).unwrap()
    };
    let to = start().binding(CONNECTION);
    let first = Generous.start(Value::Null, to).await.unwrap();
    assert_eq!(all_words(first), Some(greedy()));

    let leader = Leader::with(vec![Box::new(SshKey), Box::new(Generous)]);
    let proof = |subject: &str| Proof {
        method: "generous".into(),
        subject: subject.into(),
    };
    let log_in = async || {
        let login = unfinished(leader.start(start(), now()).await.unwrap());
        assert_eq!(login.reply(), &greedy());
        leader.next(login, greedy(), CONNECTION, now()).await
    };

    // Not in the list. Neither is the part that it did not make up.
    leader.add("ann", Kind::Viewer, proof("248289761001"));
    let failure = log_in().await.err().unwrap();
    assert!(failure.reason().contains("nobody is registered"));

    leader.change(|users| users[0].proofs = vec![proof(SOMEBODY)]);
    let certificate = details(log_in().await.unwrap());
    assert_eq!(certificate.mark.to_string(), "netanvil:viewer:ann");
    assert_eq!(certificate.until, now() + DAY);

    // The same subject of another method is somebody else.
    let other = Proof {
        method: "ssh-key".into(),
        subject: SOMEBODY.into(),
    };
    leader.change(|users| users[0].proofs = vec![other]);
    assert!(log_in().await.is_err());
}

/// It needs three messages, and time between them. In between, somebody has to
/// do something elsewhere.
#[derive(Clone, Default)]
struct Patient {
    seen: Arc<Mutex<Vec<(Value, Binding)>>>,
}

impl Patient {
    fn step(&self, message: Value, to: Binding) -> Result<Step, Refused> {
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

    fn start(&self, message: Value, to: Binding) -> BoxFuture<'_, Result<Step, Refused>> {
        Box::pin(async move { self.step(message, to) })
    }
}

impl Exchange for Patient {
    fn next(
        self: Box<Self>,
        message: Value,
        to: Binding,
    ) -> BoxFuture<'static, Result<Step, Refused>> {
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

    let login = unfinished(leader.start(start, now()).await.unwrap());
    assert_eq!(login.reply(), &json!({ "round": 1 }));
    assert_eq!(login.wait(now()), Duration::from_secs(5));

    // Too early, so the method does not even see it.
    let early = now() + Duration::from_secs(4);
    let login = leader.next(login, "early".into(), [1; 32], early).await;
    let login = unfinished(login.unwrap());
    assert_eq!(login.reply(), &json!({ "round": 1 }));
    assert_eq!(login.wait(early), Duration::from_secs(1));

    let second = now() + Duration::from_secs(5);
    let login = leader.next(login, "two".into(), [2; 32], second).await;
    let login = unfinished(login.unwrap());
    assert_eq!(login.reply(), &json!({ "round": 2 }));
    assert_eq!(login.wait(second), Duration::from_secs(10));
    assert!(leader.record().is_empty());

    let third = second + Duration::from_secs(60);
    assert_eq!(login.wait(third), Duration::ZERO);
    let done = leader.next(login, "three".into(), [3; 32], third).await;
    let certificate = details(done.unwrap());
    assert_eq!(certificate.mark.to_string(), "netanvil:operator:ann");
    assert_eq!(certificate.until, third + DAY);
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
    let login = unfinished(leader.start(start, now()).await.unwrap());
    leader.change(|users| users.clear());
    let next = leader.next(login, Value::Null, CONNECTION, now()).await;
    let failure = next.err().unwrap();
    assert!(failure.reason().contains("nobody is registered"));
}
