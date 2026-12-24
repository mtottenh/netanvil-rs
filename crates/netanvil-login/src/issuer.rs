//! Who gets a certificate.

use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use netanvil_certs::{Details, Login, PublicKey, Request, UserCa};
use netanvil_serve::{Mark, Name};
use serde_json::Value;

use crate::{Binding, Exchange, Method, Proof, Start, Step, Subject, Unproven, User, Users};

/// Gives certificates to those who can prove that they are in the list of users.
///
/// The [`Method`] only finds out who somebody is. Everything else is done here,
/// in this order and in the same way for all methods:
///
/// 1. The proof. Whoever fails here has not learned anything about the list.
/// 2. The list as it is now: is there an entry with this proof, does it have
///    this name, and is its time not over?
/// 3. Name, role and dates of the certificate come from the list, only the key
///    from the client.
/// 4. The login is recorded, and only then the certificate is given away.
///
/// A login ends after 15 minutes, however many messages it needs.
pub struct Issuer {
    methods: Vec<Box<dyn Method>>,
    ca: UserCa,
    users: PathBuf,
}

/// How it goes on after a message of a client.
pub enum Outcome {
    /// With this certificate, in PEM form.
    Certificate(String),
    /// With the next message.
    Unfinished(Unfinished),
}

/// A login that needs one more message.
pub struct Unfinished {
    asked: Asked,
    reply: Value,
    not_before: SystemTime,
    then: Box<dyn Exchange>,
}

/// What the first message has fixed. No later one can change it.
struct Asked {
    name: Name,
    method: &'static str,
    key: PublicKey,
    /// See [`Binding::request`].
    request: [u8; 32],
    /// The end of this login.
    until: SystemTime,
}

impl Asked {
    /// How long a login can take, from the first message on.
    const MINUTES: u64 = 15;

    /// An error if the login has ended by now.
    fn check_time(&self, now: SystemTime) -> Result<(), Failure> {
        if now < self.until {
            return Ok(());
        }
        Err(Failure::Unusable(format!(
            "this login has taken more than {} minutes. Begin again",
            Self::MINUTES
        )))
    }
}

/// A login that is about to succeed.
pub struct Granted<'a> {
    pub user: &'a User,
    pub proof: &'a Proof,
    pub certificate: &'a Details,
}

/// Why there is no certificate. The client is not told everything.
#[derive(Debug)]
pub enum Failure {
    /// The message is wrong or comes too late, whoever has sent it.
    Unusable(String),
    /// Somebody could not prove that he is in the list of users.
    Refused(String),
    /// Nobody can log in at the moment, or not with this method.
    Unavailable(String),
}

impl Failure {
    /// What the client is told. If it was refused, that is always the same.
    /// Otherwise somebody could find out who is in the list.
    pub fn answer(&self) -> &str {
        match self {
            Self::Unusable(why) => why,
            Self::Refused(_) => {
                "the login was refused. Either the proof is wrong, or the leader's list of users \
                 does not have this name with this proof, or only until a time that is over. The \
                 log of the leader says which"
            }
            Self::Unavailable(_) => {
                "nobody can log in like this at the moment. The log of the leader says why"
            }
        }
    }

    /// What the log of the leader says.
    pub fn reason(&self) -> &str {
        match self {
            Self::Unusable(why) | Self::Refused(why) | Self::Unavailable(why) => why,
        }
    }
}

impl From<Unproven> for Failure {
    fn from(why: Unproven) -> Self {
        match why {
            Unproven::Refused(why) => Self::Refused(why),
            Unproven::Unavailable(why) => Self::Unavailable(why),
        }
    }
}

fn unavailable(why: impl fmt::Display) -> Failure {
    Failure::Unavailable(why.to_string())
}

impl Issuer {
    /// `users` is the file with the list.
    pub fn new(ca: UserCa, users: PathBuf, methods: Vec<Box<dyn Method>>) -> Self {
        Self { methods, ca, users }
    }

    /// Deal with the first message of a client. `connection` is
    /// [`Binding::connection`]. If `record` fails, there is no certificate.
    ///
    /// `now` is asked again after the proof, which can take its time.
    pub async fn start<E: fmt::Display>(
        &self,
        start: Start,
        connection: [u8; 32],
        now: impl Fn() -> SystemTime,
        record: impl FnOnce(&Granted) -> Result<(), E>,
    ) -> Result<Outcome, Failure> {
        let to = start.binding(connection);
        let Start {
            version,
            name,
            method,
            request,
            message,
        } = start;
        if version != Start::VERSION {
            return Err(Failure::Unusable(format!(
                "this leader knows version {} of the login, not {version}",
                Start::VERSION
            )));
        }
        let method = self.methods.iter().find(|known| known.id() == method);
        let method = method.ok_or_else(|| {
            let known: Vec<_> = self.methods.iter().map(|method| method.id()).collect();
            Failure::Unusable(format!(
                "one can log in at this leader with: {}",
                known.join(", ")
            ))
        })?;
        let request = Request::from_pem(request.as_bytes())
            .map_err(|e| Failure::Unusable(format!("the certificate request: {e}")))?;
        let asked = Asked {
            name: name.parse().map_err(Failure::Unusable)?,
            method: method.id(),
            key: request.key,
            request: to.request,
            until: now() + Duration::from_secs(60 * Asked::MINUTES),
        };
        let step = method.start(message, to).await?;
        self.go_on(asked, step, now(), record)
    }

    /// Deal with the next message of a client. The method does not see one that
    /// comes too early or too late.
    pub async fn next<E: fmt::Display>(
        &self,
        login: Unfinished,
        message: Value,
        connection: [u8; 32],
        now: impl Fn() -> SystemTime,
        record: impl FnOnce(&Granted) -> Result<(), E>,
    ) -> Result<Outcome, Failure> {
        let came = now();
        login.asked.check_time(came)?;
        if came < login.not_before {
            return Ok(Outcome::Unfinished(login));
        }
        let Unfinished { asked, then, .. } = login;
        let to = Binding {
            connection,
            request: asked.request,
        };
        let step = then.next(message, to).await?;
        self.go_on(asked, step, now(), record)
    }

    fn go_on<E: fmt::Display>(
        &self,
        asked: Asked,
        step: Step,
        now: SystemTime,
        record: impl FnOnce(&Granted) -> Result<(), E>,
    ) -> Result<Outcome, Failure> {
        asked.check_time(now)?;
        let Subject(subject) = match step {
            Step::Proven(subject) => subject,
            Step::Ask {
                reply,
                not_before: wait,
                then,
            } => {
                // This can come from a service that the method has asked, so it can
                // be anything.
                let not_before = now.checked_add(wait).filter(|time| *time < asked.until);
                let not_before = not_before.ok_or_else(|| {
                    Failure::Unusable(format!(
                        "this login would take more than {} minutes, because {} asks for a wait \
                         of {} s. Begin again",
                        Asked::MINUTES,
                        asked.method,
                        wait.as_secs()
                    ))
                })?;
                return Ok(Outcome::Unfinished(Unfinished {
                    asked,
                    reply,
                    not_before,
                    then,
                }));
            }
        };
        let proof = Proof {
            method: asked.method.into(),
            subject,
        };
        let users = Users::read(&self.users).map_err(unavailable)?;
        let user = users.with_proof(&proof);
        let user =
            user.ok_or_else(|| Failure::Refused(format!("nobody is registered with {proof}")))?;
        if user.name != asked.name {
            return Err(Failure::Refused(format!(
                "{proof} belongs to {}, but somebody wanted to log in with it as {}",
                user.name, asked.name
            )));
        }
        user.check_time(now).map_err(Failure::Refused)?;

        let mark = Mark {
            kind: user.role,
            name: user.name.clone(),
        };
        let login = Login {
            user: user.id(),
            proof: proof.fingerprint(),
        };
        let until = user.until.map(SystemTime::from);
        let draft = self.ca.sign(mark, login, &asked.key, until, now);
        let given = draft.map_err(unavailable)?.record(|certificate| {
            record(&Granted {
                user,
                proof: &proof,
                certificate,
            })
        });
        let given = given.map_err(|e| {
            unavailable(format!(
                "the login of {} cannot be recorded: {e}",
                user.name
            ))
        })?;
        Ok(Outcome::Certificate(given))
    }
}

impl Unfinished {
    /// For the client.
    pub fn reply(&self) -> &Value {
        &self.reply
    }

    /// How long the client has to wait with its next message.
    pub fn wait(&self, now: SystemTime) -> Duration {
        self.not_before.duration_since(now).unwrap_or_default()
    }
}
