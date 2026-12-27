//! The view of a test that runs on agents.
//!
//! Their leader, which is this program or one elsewhere, is asked what is new and told
//! what somebody wants, by a task of its own: the thread of the view waits for neither.

use std::cell::RefCell;
use std::future::pending;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_dashboard::{App, Command, CtrlC, Source};
use netanvil_distributed::{
    Answer, CancelResult, LeaderClient, LeaderError, Question, TestId, TestInfo, TestQueue,
    TestStatus,
};
use netanvil_proto::log::Log;
use netanvil_proto::watch::{About, Phase};
use netanvil_types::HoldCommand;
use tokio::sync::Notify;

use super::{note, without_view, IsOpen, Output, View, ENDS};

/// Knows how the test is, and takes commands for it.
pub trait Leader {
    /// The error says why it does not answer.
    async fn look(&self, question: &Question) -> Result<Answer, String>;

    async fn tell(&self, command: Command) -> Result<(), NotDone>;
}

/// Why a command had no effect.
#[derive(Debug, Clone, PartialEq)]
pub struct NotDone {
    pub why: String,
    /// Otherwise, it can have had one.
    pub is_sure: bool,
}

impl NotDone {
    fn for_sure(why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            is_sure: true,
        }
    }
}

impl From<LeaderError> for NotDone {
    fn from(error: LeaderError) -> Self {
        Self {
            is_sure: !matches!(error, LeaderError::NoAnswer(_)),
            why: error.to_string(),
        }
    }
}

impl std::fmt::Display for NotDone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let begin = match self.is_sure {
            true => "No effect",
            false => "It is not known whether this had an effect",
        };
        write!(f, "{begin}: {}.", self.why)
    }
}

/// The leader is this program.
pub struct Here {
    pub queue: TestQueue,
    pub id: TestId,
}

impl Leader for Here {
    async fn look(&self, question: &Question) -> Result<Answer, String> {
        let known = self.queue.look(&self.id, question);
        let (info, news) = known.ok_or("the test is not known any more")?;
        Ok(Answer {
            release: crate::VERSION.into(),
            info,
            may_change: true,
            news,
        })
    }

    async fn tell(&self, command: Command) -> Result<(), NotDone> {
        let (queue, id) = (&self.queue, &self.id);
        let sent = match command {
            Command::Hold(rate) => queue.hold_own(id, HoldCommand::Hold(rate)),
            Command::Release => queue.hold_own(id, HoldCommand::Release),
            Command::Stop | Command::StopNow => {
                return match queue.stop_own(id, command == Command::StopNow) {
                    CancelResult::AlreadyDone(_) | CancelResult::NotFound => {
                        Err(NotDone::for_sure("the test is over"))
                    }
                    _ => Ok(()),
                }
            }
        };
        sent.map_err(|why| NotDone::for_sure(why.to_string()))
    }
}

/// The leader is another program, and mostly on another machine.
pub struct Elsewhere {
    leader: LeaderClient,
    known: RefCell<Known>,
}

impl Elsewhere {
    pub fn new(leader: LeaderClient, info: TestInfo) -> Self {
        let known = Known {
            info,
            is_ending: false,
            is_silent: false,
        };
        Self {
            leader,
            known: RefCell::new(known),
        }
    }

    /// What became of the test, for somebody who does not look any more.
    pub fn last_words(&self) -> String {
        let known = self.known.borrow();
        known.last_words(&self.leader.url(&known.info.id, "result"))
    }
}

/// What the leader has said about a test.
struct Known {
    info: TestInfo,
    /// Somebody has told the test to end, or it sends nothing any more.
    is_ending: bool,
    /// There was no answer to the last question.
    is_silent: bool,
}

impl Known {
    fn take_in(&mut self, answer: &Answer) {
        let last = answer.news.snapshots.last();
        self.is_ending |= answer.info.stopped_by.is_some()
            || last.is_some_and(|last| last.phase == Phase::Draining);
        self.info = answer.info.clone();
    }

    fn last_words(&self, result: &str) -> String {
        let end = how_it_ended(&self.info);
        let end = end.map(|end| with_its_result(&end, &self.info, result));
        let words = end.as_deref().unwrap_or(match self.is_ending {
            _ if self.is_silent => {
                "the leader does not answer, so nobody knows how the test goes on."
            }
            true => "the test comes to its end.",
            false => "the test goes on.",
        });
        format!("{}: {words}", self.info.id)
    }
}

/// How a test has ended, and where its result is.
fn with_its_result(end: &str, info: &TestInfo, url: &str) -> String {
    match &info.not_stored {
        None => format!("{end}. Its result, for whoever has logged in:\n{url}"),
        Some(why) => format!(
            "{end}. Its result could not be stored, so it is lost when the leader ends: {why}\n\
             For whoever has logged in:\n{url}"
        ),
    }
}

impl Leader for Elsewhere {
    async fn look(&self, question: &Question) -> Result<Answer, String> {
        let id = self.known.borrow().info.id.clone();
        let answer = self.leader.look(&id, question).await;
        let mut known = self.known.borrow_mut();
        known.is_silent = answer.is_err();
        let answer = answer.map_err(|e| e.to_string())?;
        known.take_in(&answer);
        Ok(answer)
    }

    async fn tell(&self, command: Command) -> Result<(), NotDone> {
        let (leader, id) = (&self.leader, self.known.borrow().info.id.clone());
        let done = match command {
            Command::Hold(rate) => leader.hold(&id, rate).await,
            Command::Release => leader.release(&id).await,
            Command::Stop => leader.stop(&id, false).await,
            Command::StopNow => leader.stop(&id, true).await,
        };
        let done = done.map_err(NotDone::from);
        let mut known = self.known.borrow_mut();
        match &done {
            Ok(()) => {
                known.is_silent = false;
                known.is_ending |= matches!(command, Command::Stop | Command::StopNow);
            }
            Err(not_done) => known.is_silent |= !not_done.is_sure,
        }
        done
    }
}

fn in_words(command: Command) -> String {
    match command {
        Command::Hold(0.0) => "pause".into(),
        Command::Hold(rate) => format!("hold at {rate} requests per second"),
        Command::Release => "release".into(),
        Command::Stop => "stop".into(),
        Command::StopNow => "stop at once".into(),
    }
}

/// In a sentence, if the test is over.
pub fn how_it_ended(info: &TestInfo) -> Option<String> {
    Some(match (info.status, &info.error) {
        (TestStatus::Completed, _) => "the test is completed".into(),
        (TestStatus::Cancelled, _) => "the test was stopped before its end".into(),
        (TestStatus::Failed, Some(error)) => format!("the test failed: {error}"),
        (TestStatus::Failed, None) => "the test failed".into(),
        (TestStatus::Queued | TestStatus::Starting | TestStatus::Running, _) => return None,
    })
}

/// What the view is told.
enum Message {
    /// What is new, and when that came.
    News(Box<Answer>, Instant),
    /// There is no answer, and why.
    Silence(String),
    NotDone(Command, NotDone),
}

/// What somebody in front of the view wants.
enum Wish {
    LookAt(Sight),
    Tell(Command),
    /// Nothing more, and the test goes on elsewhere.
    Leave,
}

/// What somebody looks at: this agent, and whether it is one of its threads.
#[derive(Debug, Clone, Default, PartialEq)]
struct Sight {
    agent: Option<String>,
    closely: bool,
}

/// Show the view of a test whose leader is this program, if that is possible. `log` is
/// what this program says.
pub fn show(about: About, log: Arc<Log>) -> Option<(View, Teller)> {
    let (source, teller) = connect(64, log, false);
    let is_open = teller.is_open.clone();
    let shown = View::show(about, CtrlC::Interrupt, &ENDS, is_open, source);
    let view = shown.map_err(|why| without_view(&why)).ok()?;
    Some((view, teller))
}

/// Show the view of a test that goes on without this program, which `first` is the first
/// answer about. The error says why that is not possible. Whoever leaves the view makes
/// [`Teller::serve`] return, once the leader knows all that they wanted from it.
pub fn show_from_elsewhere(mut first: Answer, log: Arc<Log>) -> Result<(View, Teller), String> {
    let (_, about) = first.news.about.take().unwrap_or_default();
    let (source, mut teller) = connect(64, log, true);
    let is_open = teller.is_open.clone();
    let view = View::show(about, CtrlC::Leave, &ENDS_WATCH, is_open, source)?;
    teller.pass(first);
    Ok((view, teller))
}

/// Signals that end a program which only watches.
const ENDS_WATCH: [i32; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

/// What to ask a leader elsewhere at first. Its log is not that of this program.
pub fn first_question() -> Question {
    Question {
        lines_after: Some(0),
        ..Default::default()
    }
}

/// Both sides, with room for that many messages.
fn connect(room: usize, log: Arc<Log>, is_elsewhere: bool) -> (Remote, Teller) {
    let (sender, news) = sync_channel(room);
    let (wishes, receiver) = flume::unbounded();
    let output = Output {
        only_watches: is_elsewhere,
        ..Output::new(log)
    };
    let teller = Teller {
        news: sender,
        wishes: receiver,
        is_open: output.is_open.clone(),
        question: match is_elsewhere {
            true => first_question(),
            false => Question::default(),
        },
    };
    let remote = Remote {
        news,
        wishes,
        output,
        is_elsewhere,
        sight: Sight::default(),
    };
    (remote, teller)
}

/// The side of the leader.
pub struct Teller {
    news: SyncSender<Message>,
    wishes: flume::Receiver<Wish>,
    is_open: IsOpen,
    /// What to ask next.
    question: Question,
}

/// When to ask for more.
#[derive(Debug, PartialEq)]
enum Next {
    Now,
    Later,
    /// The test is over, and everything about it is there. Only what somebody looks at
    /// can still make a difference.
    IfWanted,
}

impl Teller {
    /// Ask the leader as often as that, and pass on what somebody wants. Returns when
    /// they have left the view of a test that goes on elsewhere.
    pub async fn serve(mut self, leader: &impl Leader, every: Duration) {
        let (sight, at_once) = (RefCell::new(Sight::default()), Notify::new());
        let (wishes, news) = (self.wishes.clone(), self.news.clone());
        let is_open = self.is_open.clone();
        let ask = async {
            while self.is_open.load(Relaxed) {
                look_at(&mut self.question, &sight.borrow());
                let next = match leader.look(&self.question).await {
                    Ok(answer) => self.pass(answer),
                    Err(why) => {
                        tracing::debug!("no news about the test: {why}");
                        let _ = self.news.try_send(Message::Silence(why));
                        Next::Later
                    }
                };
                match next {
                    Next::Now => tokio::task::yield_now().await,
                    Next::Later => tokio::select! {
                        () = tokio::time::sleep(every) => {}
                        () = at_once.notified() => {}
                    },
                    Next::IfWanted => at_once.notified().await,
                }
            }
            pending().await
        };
        let obey = async {
            while let Ok(wish) = wishes.recv_async().await {
                match wish {
                    Wish::LookAt(what) => *sight.borrow_mut() = what,
                    Wish::Tell(command) => {
                        let told = tokio::select! {
                            told = leader.tell(command) => told,
                            never = say_what_this_waits_for(&is_open, command) => never,
                        };
                        if let Err(not_done) = told {
                            tracing::warn!("{}: {not_done}", in_words(command));
                            let _ = news.try_send(Message::NotDone(command, not_done));
                        }
                    }
                    Wish::Leave => return,
                }
                at_once.notify_one();
            }
            // The view is gone.
            pending().await
        };
        tokio::select! {
            () = ask => {}
            () = obey => {}
        }
    }

    /// Hand over an answer, without waiting.
    fn pass(&mut self, answer: Answer) -> Next {
        let mut question = self.question.clone();
        question.advance(&answer.news);
        let next = match answer.info.status.is_final() {
            _ if answer.news.more => Next::Now,
            true => Next::IfWanted,
            false => Next::Later,
        };
        let news = Message::News(Box::new(answer), Instant::now());
        // If there is no room, the same comes again.
        if self.news.try_send(news).is_err() {
            return Next::Later;
        }
        self.question = question;
        next
    }
}

/// A leader that is slow gets the last wishes, too, but whoever has left the view has to
/// know why this program is still there.
async fn say_what_this_waits_for<T>(is_open: &AtomicBool, command: Command) -> T {
    while is_open.load(Relaxed) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    tracing::warn!(
        "waiting until the leader knows this wish: {}. To leave without that: Ctrl-C",
        in_words(command)
    );
    pending().await
}

/// Ask for what somebody looks at. That is also needed of the snapshot that is known.
fn look_at(question: &mut Question, sight: &Sight) {
    if (&question.agent, question.closely) != (&sight.agent, sight.closely) {
        question.agent.clone_from(&sight.agent);
        question.closely = sight.closely;
        question.after = question.after.saturating_sub(1);
    }
}

/// The side of the view.
struct Remote {
    news: Receiver<Message>,
    wishes: flume::Sender<Wish>,
    output: Output,
    /// The leader is another program.
    is_elsewhere: bool,
    sight: Sight,
}

impl Remote {
    fn wish(&self, wish: Wish) {
        // It fails if the test has just ended.
        let _ = self.wishes.send(wish);
    }
}

impl Source for Remote {
    fn update(&mut self, app: &mut App) -> bool {
        let mut is_new = false;
        for message in self.news.try_iter() {
            is_new = true;
            match message {
                Message::News(answer, arrived) => take_in(app, *answer, arrived),
                Message::Silence(why) => {
                    app.fall_silent(&format!("No answer from the leader: {why}. Trying again."));
                }
                Message::NotDone(command, not_done) => match not_done.is_sure {
                    true => app.notify(&not_done.to_string()),
                    false => app.notify_doubt(command, &not_done.to_string()),
                },
            }
        }
        let sight = Sight {
            agent: app.place.node().map(String::from),
            closely: app.place.thread().is_some(),
        };
        if self.sight != sight {
            self.wish(Wish::LookAt(sight.clone()));
            self.sight = sight;
        }
        // Afterwards, because the time in the log is that of the test.
        self.output.take_in(app) || is_new
    }

    fn tell(&mut self, command: Command) {
        self.output.told(command);
        self.wish(Wish::Tell(command));
    }

    fn interrupted(&mut self) {
        self.output.is_ending = true;
    }

    fn left(&mut self) {
        if self.is_elsewhere {
            // There is nothing else to do here.
            self.output.is_open.store(false, Relaxed);
            self.wish(Wish::Leave);
        } else {
            self.output.left();
        }
    }

    fn stood_still(&mut self, time: Duration) {
        if self.is_elsewhere {
            return;
        }
        tracing::warn!(
            "this leader stood still for {:.1} s, because this program was stopped: agents that \
             do not hear from their leader for a few seconds stop a test",
            time.as_secs_f64()
        );
    }

    fn cover(&mut self) {
        self.output.cover();
    }

    fn uncover(&mut self) {
        self.output.uncover();
    }
}

fn take_in(app: &mut App, answer: Answer, arrived: Instant) {
    let news = answer.news;
    app.may_change = answer.may_change;
    app.silence = None;
    if let Some((_, about)) = news.about {
        app.model.describe(about);
    }
    let last = news.snapshots.last().map_or(0.0, |last| last.at);
    let taken = arrived.checked_sub(Duration::from_millis(news.age_ms));
    for snapshot in news.snapshots {
        let earlier = Duration::try_from_secs_f64(last - snapshot.at).unwrap_or_default();
        let taken = taken.and_then(|taken| taken.checked_sub(earlier));
        app.model.push(snapshot, taken.unwrap_or(arrived));
    }
    // It belongs to the latest snapshot.
    if news.control.is_some() && !news.more {
        app.model.set_control(news.control, news.held);
    }
    for line in news.lines {
        app.model.write(line, arrived);
    }
    if let Some(end) = how_it_ended(&answer.info).filter(|_| !news.more) {
        // The leader forgets the figures of a test soon after the next one has begun.
        if app.latest().is_some_and(|now| now.phase != Phase::Finished) {
            let text = "(the last figures of this test are missing: the leader has them no more)";
            app.model.write(note(text.into()), arrived);
        }
        app.end(&end, arrived);
    }
}

#[cfg(test)]
pub mod tests {
    use std::cell::Cell;
    use std::future::Future;

    use super::*;
    use netanvil_certs::testing::machine;
    use netanvil_distributed::{News, TestInfo, TestStatus};
    use netanvil_proto::log::Level;
    use netanvil_proto::watch::{Node, Snapshot};
    use netanvil_serve::{Kind, Port};

    /// How a leader describes a test about which there is nothing more to say.
    pub fn test(id: &str, status: TestStatus) -> TestInfo {
        let info = serde_json::json!({
            "id": id,
            "status": status,
            "created_at": "",
            "config_summary": "",
        });
        serde_json::from_value(info).unwrap()
    }

    /// Has five snapshots, one for each second, and two of them fit into an answer.
    #[derive(Default)]
    struct MadeUp {
        questions: RefCell<Vec<Question>>,
        told: RefCell<Vec<Command>>,
        is_silent: Cell<bool>,
        is_over: Cell<bool>,
    }

    impl Leader for MadeUp {
        async fn look(&self, question: &Question) -> Result<Answer, String> {
            self.questions.borrow_mut().push(question.clone());
            if self.is_silent.get() {
                return Err("it sleeps".into());
            }
            let new = (1..=5).filter(|number| *number > question.after);
            let new: Vec<_> = new.collect();
            let snapshots = new.iter().take(2).map(|number| Snapshot {
                number: *number,
                at: *number as f64,
                phase: Phase::Running,
                nodes: vec![Node::default()],
                ..Default::default()
            });
            let snapshots: Vec<_> = snapshots.collect();
            Ok(Answer {
                release: String::new(),
                info: test(
                    "t",
                    match self.is_over.get() {
                        true => TestStatus::Completed,
                        false => TestStatus::Running,
                    },
                ),
                may_change: false,
                news: News {
                    more: snapshots.len() < new.len(),
                    // Asked in the seventh second of the test.
                    age_ms: 1_000 * (7 - snapshots.last().map_or(0, |last| last.number)),
                    snapshots,
                    ..Default::default()
                },
            })
        }

        async fn tell(&self, command: Command) -> Result<(), NotDone> {
            self.told.borrow_mut().push(command);
            let error = match command {
                Command::Release => LeaderError::Refused("nobody holds it".into()),
                _ if self.is_silent.get() => LeaderError::NoAnswer("it sleeps".into()),
                _ => return Ok(()),
            };
            Err(error.into())
        }
    }

    fn connected(room: usize) -> (Remote, Teller) {
        connect(room, Arc::new(Log::new(10)), false)
    }

    const EVERY: Duration = Duration::from_secs(10);

    fn app(now: Instant) -> App {
        let about = About {
            on_agents: true,
            ..Default::default()
        };
        App::new(about, now)
    }

    /// Let it work for that long, unless it comes to an end.
    async fn serve(teller: Teller, leader: &MadeUp, time: Duration) -> bool {
        let serve = teller.serve(leader, EVERY);
        tokio::time::timeout(time, serve).await.is_ok()
    }

    #[tokio::test(start_paused = true)]
    async fn what_comes_in_parts_is_there_at_once_and_as_old_as_it_is() {
        let (mut view, teller) = connected(64);
        let (leader, began) = (MadeUp::default(), Instant::now());
        assert!(!serve(teller, &leader, EVERY / 2).await);
        let asked: Vec<_> = leader.questions.borrow().iter().map(|q| q.after).collect();
        assert_eq!(asked, [0, 2, 4]);
        let mut app = app(began);
        assert!(view.update(&mut app));
        let history = app.model.history.iter();
        let numbers: Vec<_> = history.map(|moment| moment.now.number).collect();
        assert_eq!(numbers, [1, 2, 3, 4, 5]);
        assert!(!app.may_change);
        // The latest snapshot is of the fifth second, and it is two seconds old.
        let time = app.model.time(Instant::now()).unwrap();
        assert!((7.0..60.0).contains(&time), "{time}");
        assert!(!view.update(&mut app), "nothing is new");
    }

    #[tokio::test(start_paused = true)]
    async fn what_finds_no_room_comes_again() {
        let (mut view, teller) = connected(1);
        let (leader, mut app) = (MadeUp::default(), app(Instant::now()));
        let serve = teller.serve(&leader, EVERY);
        tokio::pin!(serve);
        for last in [2, 4, 5] {
            assert!(tokio::time::timeout(EVERY / 2, &mut serve).await.is_err());
            view.update(&mut app);
            assert_eq!(app.latest().unwrap().number, last);
            // Nobody asks all the time meanwhile.
            assert!(leader.questions.borrow().len() <= 2 * last as usize);
            assert!(tokio::time::timeout(EVERY / 2, &mut serve).await.is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn wishes_are_passed_on_at_once() {
        let (mut view, teller) = connected(64);
        let (leader, mut app) = (MadeUp::default(), app(Instant::now()));
        let serve = teller.serve(&leader, EVERY);
        tokio::pin!(serve);
        let moment = Duration::from_millis(1);
        assert!(tokio::time::timeout(moment, &mut serve).await.is_err());
        view.update(&mut app);
        // Another agent: the latest snapshot is wanted again, now with its threads.
        app.place = netanvil_dashboard::model::Place::Node("a".into());
        view.update(&mut app);
        assert!(tokio::time::timeout(moment, &mut serve).await.is_err());
        let last = leader.questions.borrow().last().cloned();
        let expected = Question {
            after: 4,
            agent: Some("a".into()),
            ..Default::default()
        };
        assert_eq!(last, Some(expected));

        let wanted = [
            Command::Hold(5.0),
            Command::Release,
            Command::Stop,
            Command::StopNow,
        ];
        wanted.into_iter().for_each(|command| view.tell(command));
        // The program does itself what a signal asks for.
        view.interrupted();
        assert!(tokio::time::timeout(moment, serve).await.is_err());
        assert_eq!(*leader.told.borrow(), wanted);
        view.update(&mut app);
        assert_eq!(app.notice(), Some("No effect: nobody holds it."));
    }

    /// Let the leader be asked for that long.
    async fn for_a_while(serve: &mut (impl Future<Output = ()> + Unpin), time: Duration) {
        assert!(tokio::time::timeout(time, serve).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_leader_that_does_not_answer_is_asked_again() {
        let (mut view, teller) = connected(64);
        let (leader, mut app) = (MadeUp::default(), app(Instant::now()));
        let serve = teller.serve(&leader, EVERY);
        tokio::pin!(serve);
        leader.is_silent.set(true);
        for_a_while(&mut serve, 3 * EVERY - EVERY / 2).await;
        assert_eq!(leader.questions.borrow().len(), 3);
        assert!(view.update(&mut app));
        let said = "No answer from the leader: it sleeps. Trying again.";
        assert_eq!(app.silence.as_deref(), Some(said));
        // Nobody knows what became of that.
        view.tell(Command::Stop);
        for_a_while(&mut serve, EVERY / 4).await;
        view.update(&mut app);
        let said = "It is not known whether this had an effect: it sleeps.";
        assert_eq!(app.notice(), Some(said));

        leader.is_silent.set(false);
        for_a_while(&mut serve, EVERY).await;
        view.update(&mut app);
        assert_eq!(app.silence, None);
        assert_eq!(app.latest().unwrap().number, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn a_test_that_is_over_stays_as_it_is() {
        let (mut view, teller) = connected(64);
        let (leader, mut app) = (MadeUp::default(), app(Instant::now()));
        let serve = teller.serve(&leader, EVERY);
        tokio::pin!(serve);
        leader.is_over.set(true);
        for_a_while(&mut serve, 5 * EVERY).await;
        view.update(&mut app);
        // Not before everything about it was there.
        let history = app.model.history.iter();
        let phases: Vec<_> = history.map(|moment| moment.now.phase).collect();
        assert_eq!((phases.len(), phases[4]), (6, Phase::Running));
        assert_eq!(phases[5], Phase::Finished);
        assert_eq!(app.outcome.as_deref(), Some("the test is completed"));
        // This leader does not say how it was then.
        let lines = |app: &App| {
            app.model
                .log
                .iter()
                .map(|entry| entry.text.clone())
                .collect()
        };
        let lines_then: Vec<_> = lines(&app);
        assert_eq!(lines_then.len(), 1);
        assert!(lines_then[0].contains("figures of this test are missing"));
        assert_eq!(leader.questions.borrow().len(), 3);
        // Somebody looks at another agent.
        app.place = netanvil_dashboard::model::Place::Node("a".into());
        view.update(&mut app);
        for_a_while(&mut serve, 5 * EVERY).await;
        assert_eq!(leader.questions.borrow().len(), 4);
        view.update(&mut app);
        assert_eq!((app.model.history.len(), lines(&app)), (6, lines_then));
    }

    #[test]
    fn nothing_is_missing_if_the_leader_knows_the_end() {
        let mut app = app(Instant::now());
        for (status, phase) in [
            (TestStatus::Running, Phase::Running),
            (TestStatus::Completed, Phase::Finished),
        ] {
            let number = app.latest().map_or(0, |last| last.number) + 1;
            let snapshot = Snapshot {
                number,
                phase,
                ..Default::default()
            };
            let answer = Answer {
                release: String::new(),
                info: test("t", status),
                may_change: false,
                news: News {
                    snapshots: vec![snapshot],
                    ..Default::default()
                },
            };
            take_in(&mut app, answer, Instant::now());
        }
        assert_eq!(app.outcome.as_deref(), Some("the test is completed"));
        assert_eq!(app.model.history.len(), 2);
        assert!(app.model.log.is_empty());
    }

    #[test]
    fn everybody_understands_how_a_test_has_ended() {
        let info = |status, error: Option<&str>| TestInfo {
            status,
            error: error.map(String::from),
            ..serde_json::from_value(serde_json::json!({
                "id": "t", "status": "queued", "created_at": "", "config_summary": "",
            }))
            .unwrap()
        };
        for (status, error, expected) in [
            (TestStatus::Queued, None, None),
            (TestStatus::Starting, None, None),
            (TestStatus::Running, None, None),
            (TestStatus::Completed, None, Some("the test is completed")),
            (
                TestStatus::Cancelled,
                None,
                Some("the test was stopped before its end"),
            ),
            (TestStatus::Failed, None, Some("the test failed")),
            (
                TestStatus::Failed,
                Some("no agents"),
                Some("the test failed: no agents"),
            ),
        ] {
            assert_eq!(how_it_ended(&info(status, error)).as_deref(), expected);
        }
    }

    /// Whoever leaves gets to know what has become of the test, as far as that is known.
    #[test]
    fn last_words_say_no_more_than_what_is_known() {
        let answer = |status, phase| Answer {
            release: String::new(),
            info: test("t-1", status),
            may_change: false,
            news: News {
                snapshots: vec![Snapshot {
                    phase,
                    ..Default::default()
                }],
                ..Default::default()
            },
        };
        let running = || answer(TestStatus::Running, Phase::Running);
        let after = |answers: &[Answer], is_silent| {
            let mut known = Known {
                info: test("t-1", TestStatus::Starting),
                is_ending: false,
                is_silent,
            };
            answers.iter().for_each(|answer| known.take_in(answer));
            known.last_words("https://url/")
        };
        assert_eq!(after(&[running()], false), "t-1: the test goes on.");
        let silent = "t-1: the leader does not answer, so nobody knows how the test goes on.";
        assert_eq!(after(&[running()], true), silent);

        // Whoever has stopped it.
        let ends = "t-1: the test comes to its end.";
        let draining = answer(TestStatus::Running, Phase::Draining);
        assert_eq!(after(&[draining, running()], false), ends);
        let mut stopped = running();
        let somebody = machine().caller(Port::LeaderServer, Kind::Operator, "olga");
        stopped.info.stopped_by = Some(somebody.who().clone());
        assert_eq!(after(&[stopped], false), ends);

        let mut over = answer(TestStatus::Completed, Phase::Finished);
        let expected = "t-1: the test is completed. Its result, for whoever has logged in:\n\
                        https://url/";
        assert_eq!(after(&[over.clone()], true), expected);
        over.info.not_stored = Some("the disk is full".into());
        let words = after(&[over], false);
        assert!(words.contains("lost when the leader ends: the disk is full\nFor"));
    }

    /// What `watch` says is not about the machine of the leader.
    #[test]
    fn the_log_tells_whoever_watches_from_the_leader() {
        for (is_elsewhere, writer) in [(false, "leader"), (true, "watch")] {
            let log = Arc::new(Log::new(10));
            log.write(Level::Warn, None, "cannot read it".into());
            let (mut view, _teller) = connect(64, log, is_elsewhere);
            let mut app = app(Instant::now());
            assert!(view.update(&mut app));
            let lines = app.model.log.iter();
            let lines: Vec<_> = lines.map(|line| (line.writer(), &*line.text)).collect();
            assert_eq!(lines, [(writer, "cannot read it")]);
        }
    }

    /// Whoever leaves the view of a test elsewhere is done with this program, but not
    /// before the leader knows what they wanted.
    #[tokio::test(start_paused = true)]
    async fn whoever_only_watches_can_go() {
        let (mut view, teller) = connect(64, Arc::new(Log::new(10)), true);
        assert_eq!(teller.question.lines_after, Some(0));
        let leader = MadeUp::default();
        view.tell(Command::Hold(5.0));
        view.tell(Command::Stop);
        view.left();
        assert!(serve(teller, &leader, EVERY).await);
        let told = [Command::Hold(5.0), Command::Stop];
        assert_eq!(*leader.told.borrow(), told);
    }

    #[tokio::test(start_paused = true)]
    async fn nobody_is_asked_for_a_view_that_was_left() {
        let (mut view, teller) = connected(64);
        let leader = MadeUp::default();
        view.left();
        view.tell(Command::Stop);
        assert!(!serve(teller, &leader, 3 * EVERY).await);
        assert_eq!(*leader.questions.borrow(), []);
        assert_eq!(*leader.told.borrow(), [Command::Stop]);
        // Not even the one who shows it has to be there.
        let (view, teller) = connected(64);
        drop(view);
        assert!(!serve(teller, &leader, 3 * EVERY).await);
    }
}
