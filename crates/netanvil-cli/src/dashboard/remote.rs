//! The view of a test that runs on agents.
//!
//! Their leader, which is this program or one elsewhere, is asked what is new and told
//! what somebody wants, by a task of its own: the thread of the view waits for neither.

use std::cell::{Cell, RefCell};
use std::future::pending;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_dashboard::{App, Command, CtrlC, Source};
use netanvil_distributed::{
    Answer, CancelResult, LeaderClient, LeaderError, Question, TestId, TestInfo, TestQueue,
    TestStatus,
};
use netanvil_proto::live::About;
use netanvil_proto::log::Log;
use netanvil_types::HoldCommand;
use tokio::sync::Notify;

use super::{without_view, IsOpen, Output, View};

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
    /// What is known of the test.
    info: RefCell<TestInfo>,
    was_told_to_end: Cell<bool>,
    /// There was no answer to the last question.
    is_silent: Cell<bool>,
}

impl Elsewhere {
    pub fn new(leader: LeaderClient, info: TestInfo) -> Self {
        Self {
            leader,
            info: RefCell::new(info),
            was_told_to_end: Cell::new(false),
            is_silent: Cell::new(false),
        }
    }

    /// What became of the test, for somebody who does not look any more.
    pub fn last_words(&self) -> String {
        let info = self.info.borrow();
        let id = &info.id;
        match how_it_ended(&info) {
            Some(end) => format!(
                "{id}: {end}. Its result, for those with a certificate:\n{}",
                self.leader.url(id, "result")
            ),
            None if self.is_silent.get() => {
                format!("{id}: the leader does not answer, so nobody knows how the test goes on.")
            }
            None if self.was_told_to_end.get() => format!("{id}: the test comes to its end."),
            None => format!("{id}: the test goes on."),
        }
    }
}

impl Leader for Elsewhere {
    async fn look(&self, question: &Question) -> Result<Answer, String> {
        let id = self.info.borrow().id.clone();
        let answer = self.leader.look(&id, question).await;
        self.is_silent.set(answer.is_err());
        let answer = answer.map_err(|e| e.to_string())?;
        *self.info.borrow_mut() = answer.info.clone();
        Ok(answer)
    }

    async fn tell(&self, command: Command) -> Result<(), NotDone> {
        let (leader, id) = (&self.leader, self.info.borrow().id.clone());
        let done = match command {
            Command::Hold(rate) => leader.hold(&id, rate).await,
            Command::Release => leader.release(&id).await,
            Command::Stop => leader.stop(&id, false).await,
            Command::StopNow => leader.stop(&id, true).await,
        };
        if done.is_ok() && matches!(command, Command::Stop | Command::StopNow) {
            self.was_told_to_end.set(true);
        }
        done.map_err(|e| NotDone {
            is_sure: !matches!(e, LeaderError::NoAnswer(_)),
            why: e.to_string(),
        })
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
    /// End this program, without a result.
    GiveUp,
}

/// What somebody looks at: this agent, and whether it is one of its threads.
#[derive(Debug, Clone, Default, PartialEq)]
struct Sight {
    agent: Option<String>,
    closely: bool,
}

/// Show the view of a test whose leader is this program, if that is possible. The third
/// interrupt makes [`Teller::serve`] return, and one more ends this program. `log` is
/// what this program says.
pub fn show(about: About, ends: &[i32], log: Arc<Log>) -> Option<(View, Teller)> {
    let (source, teller) = connect(64, log, false);
    let shown = View::show(about, CtrlC::Count(3), ends, teller.is_open.clone(), source);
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
    let view = View::show(about, CtrlC::Leave, &ENDS, is_open, source)?;
    teller.pass(first);
    Ok((view, teller))
}

/// Signals that end a program which only watches.
const ENDS: [i32; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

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
        sign: if is_elsewhere { "here: " } else { "" },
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
    /// that is to end this program without a result.
    pub async fn serve(mut self, leader: &impl Leader, every: Duration) {
        let (sight, at_once) = (RefCell::new(Sight::default()), Notify::new());
        let (wishes, news) = (self.wishes.clone(), self.news.clone());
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
                        if let Err(not_done) = leader.tell(command).await {
                            tracing::warn!("{}: {not_done}", in_words(command));
                            let _ = news.try_send(Message::NotDone(command, not_done));
                        }
                    }
                    Wish::GiveUp => return,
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

    fn interrupted(&mut self, times: u32) {
        match times {
            1 | 2 => self.tell(super::stop(times)),
            _ => self.wish(Wish::GiveUp),
        }
    }

    fn left(&mut self) {
        if self.is_elsewhere {
            // There is nothing else to do here.
            self.output.is_open.store(false, Relaxed);
            self.wish(Wish::GiveUp);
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
        app.end(&end, arrived);
    }
}

#[cfg(test)]
pub mod tests {
    use std::future::Future;

    use super::*;
    use netanvil_distributed::{News, TestInfo, TestStatus};
    use netanvil_proto::live::{Node, Phase, Snapshot};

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
            match command {
                Command::Release => Err(NotDone::for_sure("nobody holds it")),
                _ if self.is_silent.get() => Err(NotDone {
                    why: "it sleeps".into(),
                    is_sure: false,
                }),
                _ => Ok(()),
            }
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

        for command in [Command::Hold(5.0), Command::Release] {
            view.tell(command);
        }
        view.interrupted(1);
        view.interrupted(2);
        assert!(tokio::time::timeout(moment, &mut serve).await.is_err());
        let told = [
            Command::Hold(5.0),
            Command::Release,
            Command::Stop,
            Command::StopNow,
        ];
        assert_eq!(*leader.told.borrow(), told);
        view.update(&mut app);
        assert_eq!(app.notice(), Some("No effect: nobody holds it."));
        view.interrupted(3);
        assert!(tokio::time::timeout(moment, serve).await.is_ok());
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
        assert_eq!(leader.questions.borrow().len(), 3);
        // Somebody looks at another agent.
        app.place = netanvil_dashboard::model::Place::Node("a".into());
        view.update(&mut app);
        for_a_while(&mut serve, 5 * EVERY).await;
        assert_eq!(leader.questions.borrow().len(), 4);
        view.update(&mut app);
        assert_eq!(app.model.history.len(), 6);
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
