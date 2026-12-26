//! The way into a leader, for those in its list of users and for nobody else.

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use netanvil_certs::{Clock, Details, Error, Files, LeaderFiles, Looks, Notice, UserCa};
use netanvil_serve::{
    network, Answer, Audit, Door, Kind, LoggedIn, Refused, ServerTls, Visit, Who,
};
use rustls::pki_types::CertificateDer;
use rustls::ServerConfig;
use tokio::time::timeout;
use tracing::Level;

use crate::desk::{self, Desk};
use crate::issuer::unavailable;
use crate::messages::{Again, Message, Reply};
use crate::threads::Threads;
use crate::users::LOG_IN_AGAIN;
use crate::{Failure, Granted, Issuer, Method, Outcome, Proven, Unfinished, Users};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// The access to a leader at which people log in.
///
/// It is the [`Door`] for those who want to do that. For all others it is the
/// [`ServerTls`]: they need a certificate from there, and what it says about them has to be
/// in the list of users at this moment, for each request. So whoever is removed from the
/// list can do nothing any more, even on an open connection.
pub struct Entrance(Arc<Inner>);

struct Inner {
    tls: Arc<LeaderFiles>,
    issuer: Issuer,
    list: List,
    /// At all files, those of `tls` and the `list`.
    looks: Looks,
    audit: Audit,
    desk: Desk<Unfinished>,
    /// For whoever has to wait for the disk.
    disk: Threads,
}

impl Entrance {
    /// How many clients can use the disk at the same time. All others wait, and nobody waits
    /// for them who does something else.
    const AT_THE_DISK: usize = 4;

    /// How long somebody waits for the files who wants to submit a test.
    const PATIENCE: Duration = Duration::from_secs(10);

    /// How many logins can wait until their client says something more.
    pub const MAX_UNFINISHED: usize = desk::MAX;

    /// How many of them can be from one address.
    pub const MAX_UNFINISHED_PER_CLIENT: usize = desk::MAX_PER_CLIENT;

    /// `files` are those of the leader in its cluster. `list` is the file with the users,
    /// which has to exist. The CA for them is in the directory `ca`, and a new one is made
    /// if there is none.
    pub fn new(
        files: &Files,
        list: &Path,
        ca: &Path,
        methods: Vec<Box<dyn Method>>,
        audit: Audit,
        clock: Clock,
    ) -> Result<Arc<Self>, Error> {
        let users = Users::read(list)?;
        UserCa::open(ca, clock.now())?;
        Ok(Arc::new(Self(Arc::new(Inner {
            tls: files.leader(ca, clock)?,
            issuer: Issuer::new(ca.into(), list.into(), methods),
            list: List::new(list.into(), users),
            looks: Looks::default(),
            audit,
            desk: Desk::new(),
            disk: Threads::new(Self::AT_THE_DISK),
        }))))
    }

    /// Read the list of users and all certificates again, and use what is new. Returns what
    /// people should know now.
    pub fn refresh(&self) -> Vec<Notice> {
        self.0.refresh()
    }

    /// Do this again and again for as long as somebody uses it, and write the result to the
    /// log. See [`Files::READ_AGAIN`].
    pub fn keep_fresh(self: &Arc<Self>) -> std::io::Result<()> {
        // The rest of the leader has files of its own.
        let who = "the API of this leader".to_string();
        netanvil_certs::keep_fresh(self, |entrance| &entrance.0.looks, Self::refresh, who)
    }

    /// Deal with a message of somebody who wants to log in. Returns the user as well once he has
    /// done so.
    async fn log_in(&self, visit: Visit) -> Result<(Reply, Option<String>), Failure> {
        let Inner {
            tls,
            issuer,
            desk,
            disk,
            ..
        } = &*self.0;
        let Visit {
            client,
            connection,
            message,
        } = visit;
        self.0.is_kept_fresh().map_err(unavailable)?;
        let now = || tls.now();
        let (outcome, taken) = match Message::read(&message)? {
            Message::Start(start) => (issuer.start(start, connection, now).await?, None),
            Message::Next(next) => {
                let (taken, login) = desk.take(next.id()?)?;
                let outcome = issuer.next(login, next.message, connection, now);
                (outcome.await?, Some(taken))
            }
        };
        match outcome {
            Outcome::Unfinished(login) => {
                let (reply, wait) = (login.reply().clone(), login.wait(now()));
                let id = match taken {
                    Some(taken) => taken.put_back(login),
                    None => {
                        let rest = login.rest(now());
                        desk.keep(network(client.ip()), login, rest)?
                    }
                };
                let again = Again {
                    id: id.to_string(),
                    after: whole_seconds(wait),
                    reply,
                };
                Ok((Reply::Again(again), None))
            }
            Outcome::Proven(proven) => {
                let inner = self.0.clone();
                // If the client hangs up, it is recorded all the same that he has logged in.
                let given = disk.run(move || inner.finish(proven, client)).await;
                let (certificate, user) = given.map_err(unavailable)??;
                Ok((Reply::Certificate(certificate), Some(user)))
            }
        }
    }
}

/// Whoever comes a little too early has to wait again.
fn whole_seconds(time: Duration) -> u64 {
    time.as_secs() + u64::from(time.subsec_nanos() > 0)
}

impl Inner {
    /// Whether somebody still [looks at the files](Self::refresh). An error in the program
    /// can end that.
    fn still_looks(&self) -> Result<(), String> {
        self.tls.still_looks()?;
        self.list.still_looks()
    }

    /// The same, and whether that has happened lately. Otherwise nobody would notice any
    /// more who is removed.
    fn is_kept_fresh(&self) -> Result<(), String> {
        let is_fresh = self.still_looks();
        let is_fresh = is_fresh.and_then(|()| self.looks.check(Instant::now()));
        is_fresh.map_err(|why| format!("this leader {why}"))
    }

    fn refresh(&self) -> Vec<Notice> {
        let mut notices = self.tls.refresh();
        notices.extend(self.list.refresh(self.tls.now()));
        notices
    }

    /// The certificate, and whose it is.
    fn finish(&self, proven: Proven, client: SocketAddr) -> Result<(String, String), Failure> {
        let mut owner = String::new();
        let record = |granted: &Granted| {
            let Granted {
                user,
                proof,
                certificate,
            } = granted;
            owner = user.id().to_string();
            let who = Who {
                name: user.name.clone(),
                user: Some(owner.clone()),
                serial: certificate.serial.clone(),
            };
            let login = LoggedIn {
                who: &who,
                kind: user.role,
                method: &proof.method,
                subject: &proof.subject,
            };
            self.audit.record_login(client, &login)
        };
        let certificate = self.issuer.finish(proven, || self.tls.now(), record)?;
        // He may have been added to the list just now.
        netanvil_certs::log(self.refresh());
        Ok((certificate, owner))
    }
}

impl Door for Entrance {
    fn config(&self) -> Arc<ServerConfig> {
        self.0.tls.door()
    }

    fn answer(
        &self,
        visit: Visit,
    ) -> Pin<Box<dyn Future<Output = Result<Answer, Refused>> + Send + '_>> {
        Box::pin(async move {
            let client = visit.client;
            let answer = self.log_in(visit).await.and_then(|(reply, user)| {
                let text = serde_json::to_string(&reply).map_err(unavailable)?;
                Ok(Answer { text, user })
            });
            answer.map_err(|failure| {
                let refused = refused(&failure);
                let why = failure.reason();
                self.0.audit.record_refused_login(client, &refused, why);
                refused
            })
        })
    }
}

fn refused(failure: &Failure) -> Refused {
    let answer = failure.answer();
    match failure {
        Failure::Unusable(_) => Refused::invalid(answer),
        Failure::Refused(_) => Refused::forbidden(answer),
        Failure::Unavailable(_) => Refused::unavailable(answer),
    }
}

impl ServerTls for Entrance {
    fn kind(&self) -> Kind {
        Kind::Server
    }

    fn config(&self) -> Arc<ServerConfig> {
        self.0.tls.config()
    }

    fn needs_restart(&self) -> bool {
        self.0.still_looks().is_err() || self.0.looks.have_failed()
    }

    fn check(&self, certificates: &[CertificateDer<'static>]) -> Result<(), Refused> {
        let Inner { tls, list, .. } = &*self.0;
        self.0.is_kept_fresh().map_err(Refused::unavailable)?;
        let certificate = tls
            .check(certificates)
            .map_err(|why| Refused::forbidden(format!("{why}. {LOG_IN_AGAIN}")))?;
        let users = list.present();
        let users = users.as_ref().as_ref().map_err(|_| {
            Refused::unavailable(
                "nobody can use this leader at the moment, because its list of users cannot be \
                 read. The log of the leader says why",
            )
        })?;
        let owner = users.owner(&certificate, tls.now());
        owner.map(drop).map_err(Refused::forbidden)
    }

    /// So nobody can submit a test after a command has removed him.
    fn look(&self) -> Pin<Box<dyn Future<Output = Result<(), Refused>> + Send + '_>> {
        Box::pin(async {
            let inner = self.0.clone();
            let look = self
                .0
                .disk
                .run(move || netanvil_certs::log(inner.refresh()));
            let why = match timeout(Self::PATIENCE, look).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(why)) => why,
                Err(_) => format!("this has taken more than {} s", Self::PATIENCE.as_secs()),
            };
            tracing::warn!(
                "a test was refused because the list of users and the certificates cannot be \
                 read: {why}"
            );
            Err(Refused::unavailable(
                "nobody can submit a test at the moment, because the list of users cannot be \
                 read. The log of the leader says why",
            ))
        })
    }

    fn user(&self, certificate: &CertificateDer<'static>) -> Option<String> {
        let login = Details::read(certificate).ok()?.login?;
        Some(login.user.to_string())
    }

    fn until(&self) -> SystemTime {
        self.0.tls.until()
    }
}

/// The list of users as it was read last. If it could not be read, there is no list: with
/// an older one, somebody could come back who was removed.
struct List {
    path: PathBuf,
    /// What counts for each request. That does not wait while somebody reads the file.
    present: RwLock<Arc<Result<Users, String>>>,
    /// When people have heard that there is no list. Only whoever has this reads the file,
    /// so that nobody goes back to an older one.
    said: Mutex<Option<SystemTime>>,
}

impl List {
    fn new(path: PathBuf, users: Users) -> Self {
        Self {
            path,
            present: RwLock::new(Arc::new(Ok(users))),
            said: Mutex::default(),
        }
    }

    fn present(&self) -> Arc<Result<Users, String>> {
        self.present.read().unwrap().clone()
    }

    /// Whether somebody still reads the file. An error in the program can end that.
    fn still_looks(&self) -> Result<(), String> {
        match self.said.is_poisoned() {
            false => Ok(()),
            true => Err(
                "cannot look at its list of users any more because of an error in the program, and \
                 has to be started again"
                    .into(),
            ),
        }
    }

    fn refresh(&self, now: SystemTime) -> Option<Notice> {
        let mut said = self.said.lock().unwrap();
        let list = Arc::new(Users::read(&self.path).map_err(|e| e.to_string()));
        let is_new = list != self.present();
        if is_new {
            *self.present.write().unwrap() = list.clone();
            *said = None;
        }
        let is_time = |said| now.duration_since(said).map_or(true, |since| since >= DAY);
        match &*list {
            Ok(users) if is_new => Some(Notice {
                level: Level::INFO,
                text: format!(
                    "the list of users in {} has changed, and has {} of them now",
                    self.path.display(),
                    users.iter().count()
                ),
            }),
            Err(why) if said.is_none_or(is_time) => {
                let text = format!(
                    "{why}. Until somebody repairs that, nobody can use this leader. Tests that \
                     have begun go on"
                );
                *said = Some(now);
                Some(Notice {
                    level: Level::ERROR,
                    text,
                })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use netanvil_certs::testing::Machine;
    use rustls::pki_types::pem::PemObject;
    use serde_json::{json, Value};

    use super::*;
    use crate::{Binding, BoxFuture, Exchange, Proof, Step, Subject, Unproven, User};

    /// Asks for a second message, and the content of that is the subject.
    struct Asks;

    impl Method for Asks {
        fn id(&self) -> &'static str {
            "asks"
        }

        fn start(&self, _: Value, _: Binding) -> BoxFuture<'_, Result<Step, Unproven>> {
            Box::pin(async {
                Ok(Step::Ask {
                    reply: Value::Null,
                    not_before: Duration::ZERO,
                    then: Box::new(Asks),
                })
            })
        }
    }

    impl Exchange for Asks {
        fn next(
            self: Box<Self>,
            message: Value,
            _: Binding,
        ) -> BoxFuture<'static, Result<Step, Unproven>> {
            Box::pin(async move { Ok(Step::Proven(Subject(message.to_string()))) })
        }
    }

    fn entrance(machine: &Machine, dir: &Path) -> Arc<Entrance> {
        entrance_with(machine, dir, Asks)
    }

    /// With no user in the list.
    fn entrance_with(
        machine: &Machine,
        dir: &Path,
        method: impl Method + 'static,
    ) -> Arc<Entrance> {
        let list = dir.join("users.json");
        Users::change(&list, || machine.now(), |_| Ok(())).unwrap();
        let files = machine.dir().files(Kind::Server);
        let methods: Vec<Box<dyn Method>> = vec![Box::new(method)];
        let (audit, clock) = (Audit::default(), machine.clock());
        Entrance::new(&files, &list, &dir.join("ca"), methods, audit, clock).unwrap()
    }

    async fn say(entrance: &Entrance, message: Value) -> Result<Value, Refused> {
        let answer = ask(entrance, message).await;
        answer.map(|(reply, _)| reply)
    }

    /// The reply, and who has logged in.
    async fn ask(entrance: &Entrance, message: Value) -> Result<(Value, Option<String>), Refused> {
        let visit = Visit {
            client: ([192, 0, 2, 1], 1234).into(),
            connection: [7; 32],
            message: message.to_string().into(),
        };
        let Answer { text, user } = entrance.answer(visit).await?;
        Ok((serde_json::from_str(&text).unwrap(), user))
    }

    fn start() -> Value {
        let request = netanvil_certs::NewKey::new().unwrap().request().unwrap();
        json!({
            "version": 1,
            "name": "ann",
            "method": "asks",
            "request": request,
            "message": null,
        })
    }

    fn next(again: &Value) -> Value {
        json!({"version": 1, "id": again["again"]["id"], "message": "somebody"})
    }

    /// Nobody has to come back for that, and no message is needed.
    #[tokio::test(start_paused = true)]
    async fn an_unfinished_login_ends_by_itself() {
        let (machine, tmp) = (Machine::new(), tempfile::tempdir().unwrap());
        let entrance = entrance(&machine, tmp.path());
        let logins = || entrance.0.desk.count();
        let time = Duration::from_secs(60 * Issuer::MINUTES);
        let first = say(&entrance, start()).await.unwrap();
        tokio::time::sleep(time / 2).await;
        machine.wait(time / 2);
        let second = say(&entrance, start()).await.unwrap();
        assert_eq!(logins(), 2);
        tokio::time::sleep(time / 2 + Duration::from_secs(1)).await;
        machine.wait(time / 2 + Duration::from_secs(1));
        assert_eq!(logins(), 1);
        let refused = say(&entrance, next(&first)).await.unwrap_err();
        assert!(refused.error.contains("this login is over"), "{refused:?}");
        // The second one gets as far as the list, in which nobody is.
        let refused = say(&entrance, next(&second)).await.unwrap_err();
        assert!(
            refused.error.contains("the login was refused"),
            "{refused:?}"
        );
        assert_eq!(logins(), 0);
    }

    /// The service remembers from where that was, until he comes with the certificate.
    #[tokio::test]
    async fn the_last_answer_says_who_has_logged_in() {
        let (machine, tmp) = (Machine::new(), tempfile::tempdir().unwrap());
        let entrance = entrance(&machine, tmp.path());
        let proof = Proof {
            method: "asks".into(),
            subject: json!("somebody").to_string(),
        };
        let ann = User::new("ann".parse().unwrap(), Kind::Viewer, proof, machine.now()).unwrap();
        let user = Some(ann.id().to_string());
        let add = |users: &mut Vec<User>| {
            users.push(ann);
            Ok(())
        };
        Users::change(&entrance.0.list.path, || machine.now(), add).unwrap();

        let (again, nobody) = ask(&entrance, start()).await.unwrap();
        assert_eq!(nobody, None);
        let (reply, owner) = ask(&entrance, next(&again)).await.unwrap();
        assert_eq!(owner, user);
        let certificate = reply["certificate"].as_str().unwrap();
        let certificate = CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap();
        assert_eq!(entrance.user(&certificate), user);
    }

    /// Its end takes a while, and then there is an error in the program.
    struct EndsBadly(&'static RwLock<()>);

    impl Method for EndsBadly {
        fn id(&self) -> &'static str {
            "asks"
        }

        fn start(&self, _: Value, _: Binding) -> BoxFuture<'_, Result<Step, Unproven>> {
            struct End(&'static RwLock<()>);
            impl Exchange for End {
                fn next(
                    self: Box<Self>,
                    _: Value,
                    _: Binding,
                ) -> BoxFuture<'static, Result<Step, Unproven>> {
                    Box::pin(async { Err(Unproven::Refused("nobody".into())) })
                }
            }
            impl Drop for End {
                fn drop(&mut self) {
                    let _until = self.0.read();
                    panic!("expected");
                }
            }
            Box::pin(async {
                Ok(Step::Ask {
                    reply: Value::Null,
                    not_before: Duration::ZERO,
                    then: Box::new(End(self.0)),
                })
            })
        }
    }

    #[tokio::test]
    #[allow(
        clippy::await_holding_lock,
        clippy::readonly_write_lock,
        reason = "only the threads of the method wait for it"
    )]
    async fn the_end_of_a_login_is_no_matter_of_others() {
        static UNTIL: RwLock<()> = RwLock::new(());
        let ends = UNTIL.write().unwrap();
        let (machine, tmp) = (Machine::new(), tempfile::tempdir().unwrap());
        let entrance = entrance_with(&machine, tmp.path(), EndsBadly(&UNTIL));
        // The first ones lose their places.
        let mut last = Value::Null;
        for _ in 0..3 * Entrance::MAX_UNFINISHED_PER_CLIENT {
            last = say(&entrance, start()).await.unwrap();
        }
        assert_eq!(entrance.0.desk.count(), Entrance::MAX_UNFINISHED_PER_CLIENT);
        drop(ends);
        // This one ends while the method thinks about its answer, so there is none.
        let refused = say(&entrance, next(&last)).await.unwrap_err();
        assert_eq!(refused.status, 503, "{refused:?}");
        for _ in 0..Entrance::MAX_UNFINISHED_PER_CLIENT {
            say(&entrance, start()).await.unwrap();
        }
    }

    /// The disk may take its time.
    #[test]
    fn nobody_waits_while_the_list_is_read() {
        let (machine, tmp) = (Machine::new(), tempfile::tempdir().unwrap());
        let list = &entrance(&machine, tmp.path()).0.list;
        let _reading = list.said.lock().unwrap();
        assert!(list.present().is_ok());
    }

    /// Not every ten seconds, but also if the clock was wrong.
    #[test]
    fn people_hear_every_day_that_there_is_no_list() {
        let (machine, tmp) = (Machine::new(), tempfile::tempdir().unwrap());
        let list = &entrance(&machine, tmp.path()).0.list;
        std::fs::remove_file(&list.path).unwrap();
        let now = machine.now();
        for (time, is_said) in [
            (now, true),
            (now + DAY / 2, false),
            (now + DAY, true),
            (now, true),
            (now, false),
        ] {
            assert_eq!(list.refresh(time).is_some(), is_said, "{time:?}");
        }
    }

    /// Otherwise nobody would notice who is removed from then on.
    #[tokio::test]
    async fn nobody_comes_in_when_nobody_looks_at_the_files_any_more() {
        type Look = fn(&Machine, &Inner);
        let looks: [(Look, &str); 2] = [
            (
                |machine, entrance| {
                    // There is no such time, so whoever asks for it panics.
                    machine.wait(Duration::MAX);
                    entrance.refresh();
                },
                "files",
            ),
            (
                |_, entrance| {
                    let _reading = entrance.list.said.lock();
                    panic!("expected");
                },
                "list of users",
            ),
        ];
        for (look, what) in looks {
            let (machine, tmp) = (Machine::new(), tempfile::tempdir().unwrap());
            let entrance = entrance(&machine, tmp.path());
            // Whoever has no certificate is refused as well, but in another way.
            assert_eq!(entrance.check(&[]).unwrap_err().status, 403);
            assert!(!entrance.needs_restart());
            let looked = std::thread::scope(|threads| {
                let look = threads.spawn(|| look(&machine, &entrance.0));
                look.join()
            });
            looked.unwrap_err();
            let refused = entrance.check(&[]).unwrap_err();
            assert_eq!(refused.status, 503, "{refused:?}");
            let expected = format!("this leader cannot look at its {what} any more");
            assert!(refused.error.starts_with(&expected), "{refused:?}");
            assert!(entrance.needs_restart());
            // Another login would be of no use.
            let refused = say(&entrance, start()).await.unwrap_err();
            assert_eq!(refused.status, 503, "{refused:?}");
        }
    }

    /// A disk in the network can stop answering.
    #[tokio::test]
    async fn nobody_comes_in_while_a_look_does_not_end() {
        let (machine, tmp) = (Machine::new(), tempfile::tempdir().unwrap());
        let entrance = entrance(&machine, tmp.path());
        let is_good = entrance.check(&[]).unwrap_err();
        assert_eq!(is_good.status, 403);
        entrance.0.looks.miss();
        for refused in [
            entrance.check(&[]).unwrap_err(),
            say(&entrance, start()).await.unwrap_err(),
        ] {
            assert_eq!(refused.status, 503, "{refused:?}");
        }
        let error = entrance.check(&[]).unwrap_err().error;
        let expected = "this leader has not been able to look at its files for ";
        assert!(error.starts_with(expected), "{error}");
        // That does not repair a disk.
        assert!(!entrance.needs_restart());
        entrance.0.looks.end_look();
        assert_eq!(entrance.check(&[]).unwrap_err(), is_good);
        // An error in the program does, wherever it has ended the looks.
        entrance.0.looks.fail();
        assert_eq!(entrance.check(&[]).unwrap_err().status, 503);
        assert!(entrance.needs_restart());
    }

    /// Whoever wants to submit a test hears about that, and nobody else has to wait.
    #[tokio::test(start_paused = true)]
    #[allow(
        clippy::await_holding_lock,
        reason = "only the threads for the disk wait for it"
    )]
    async fn a_test_is_refused_if_the_disk_does_not_answer() {
        let (machine, tmp) = (Machine::new(), tempfile::tempdir().unwrap());
        let entrance = entrance(&machine, tmp.path());
        entrance.look().await.unwrap();
        let reading = entrance.0.list.said.lock().unwrap();
        // One more than can use the disk.
        let look = || entrance.look();
        let mut looks = std::pin::pin!(async {
            let refused = tokio::join!(look(), look(), look(), look(), look());
            <[_; Entrance::AT_THE_DISK + 1]>::from(refused)
        });
        let last = Duration::from_secs(1);
        tokio::select! {
            biased;
            _ = &mut looks => panic!("nobody has read the list"),
            () = tokio::time::advance(Entrance::PATIENCE - last) => {}
        }
        assert_eq!(entrance.check(&[]).unwrap_err().status, 403);
        tokio::time::advance(last).await;
        for refused in looks.await {
            let refused = refused.unwrap_err();
            assert_eq!(refused.status, 503, "{refused:?}");
        }
        drop(reading);
        entrance.look().await.unwrap();
    }

    #[tokio::test]
    async fn a_client_hears_what_is_wrong_with_its_message() {
        let (machine, tmp) = (Machine::new(), tempfile::tempdir().unwrap());
        let entrance = entrance(&machine, tmp.path());
        let changed = |field: &str, value: Value| {
            let mut start = start();
            start[field] = value;
            start
        };
        for (message, status, reason) in [
            (json!([]), 400, "no message for a login"),
            (changed("version", 2.into()), 400, "version 1 of the login"),
            (changed("method", "sso".into()), 400, "with: asks"),
            (changed("request", "PEM".into()), 400, "certificate request"),
            (changed("name", "Ann B".into()), 400, "name"),
            (next(&json!({"again": {"id": "1"}})), 400, "ID"),
        ] {
            let refused = say(&entrance, message.clone()).await.unwrap_err();
            assert_eq!(refused.status, status, "{message}: {refused:?}");
            assert!(refused.error.contains(reason), "{message}: {refused:?}");
        }
        assert_eq!(entrance.0.desk.count(), 0);
    }
}
