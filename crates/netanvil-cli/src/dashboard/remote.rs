//! The view of a test that runs on agents.
//!
//! Their leader is asked what is new, and told what somebody wants, by a task of its
//! own: the thread of the view waits for neither.

use std::cell::RefCell;
use std::future::pending;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_dashboard::{App, Command, CtrlC, Source};
use netanvil_distributed::{Answer, CancelResult, Question, TestId, TestQueue};
use netanvil_proto::live::About;
use netanvil_proto::log::Log;
use tokio::sync::Notify;

use super::{IsOpen, Output, View};

/// Knows how the test is, and takes commands for it. An error says why it does not.
pub trait Leader {
    async fn look(&self, question: &Question) -> Result<Answer, String>;

    async fn tell(&self, command: Command) -> Result<(), String>;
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

    async fn tell(&self, command: Command) -> Result<(), String> {
        let (queue, id) = (&self.queue, &self.id);
        let sent = match command {
            Command::Hold(rate) => queue.send_hold(id, rate),
            Command::Release => queue.send_release(id),
            Command::Stop | Command::StopNow => {
                return match queue.stop(id, command == Command::StopNow) {
                    CancelResult::AlreadyDone(_) | CancelResult::NotFound => {
                        Err("the test is over".into())
                    }
                    _ => Ok(()),
                }
            }
        };
        sent.map_err(|why| why.to_string())
    }
}

/// What the view is told.
enum Message {
    /// What is new, and when that came.
    News(Box<Answer>, Instant),
    /// A command had no effect, and why.
    NotDone(String),
}

/// What somebody in front of the view wants.
enum Wish {
    LookAt(Sight),
    Tell(Command),
    /// End without a result.
    GiveUp,
}

/// What somebody looks at: this agent, and whether it is one of its threads.
#[derive(Debug, Clone, Default, PartialEq)]
struct Sight {
    agent: Option<String>,
    closely: bool,
}

/// Show the view, if that is possible. The third interrupt makes [`Teller::serve`]
/// return, and one more ends this program. `log` is what this program says.
pub fn show(about: About, ends: &[i32], log: Arc<Log>) -> Option<(View, Teller)> {
    let (sender, news) = sync_channel(64);
    let (wishes, receiver) = flume::unbounded();
    let output = Output::new(log);
    let is_open = output.is_open.clone();
    let source = Remote {
        news,
        wishes,
        output,
        sight: Sight::default(),
    };
    let view = View::show(about, CtrlC::Count(3), ends, is_open.clone(), source)?;
    let teller = Teller {
        news: sender,
        wishes: receiver,
        is_open,
    };
    Some((view, teller))
}

/// The side of the leader.
pub struct Teller {
    news: SyncSender<Message>,
    wishes: flume::Receiver<Wish>,
    is_open: IsOpen,
}

impl Teller {
    /// Ask the leader as often as that, and pass on what somebody wants. Returns when
    /// that is to end this program without a result.
    pub async fn serve(self, leader: &impl Leader, every: Duration) {
        let (sight, at_once) = (RefCell::new(Sight::default()), Notify::new());
        let ask = async {
            let mut question = Question::default();
            while self.is_open.load(Relaxed) {
                look_at(&mut question, &sight.borrow());
                let has_more = match leader.look(&question).await {
                    Ok(answer) => self.pass(answer, &mut question),
                    Err(why) => {
                        tracing::debug!("no news about the test: {why}");
                        false
                    }
                };
                if has_more {
                    tokio::task::yield_now().await;
                    continue;
                }
                tokio::select! {
                    () = tokio::time::sleep(every) => {}
                    () = at_once.notified() => {}
                }
            }
            pending().await
        };
        let obey = async {
            while let Ok(wish) = self.wishes.recv_async().await {
                match wish {
                    Wish::LookAt(what) => *sight.borrow_mut() = what,
                    Wish::Tell(command) => {
                        if let Err(why) = leader.tell(command).await {
                            tracing::warn!("this had no effect: {why}");
                            let _ = self.news.try_send(Message::NotDone(why));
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

    /// Hand over an answer, without waiting. Returns whether there is more.
    fn pass(&self, answer: Answer, question: &mut Question) -> bool {
        let (mut next, has_more) = (question.clone(), answer.news.more);
        next.advance(&answer.news);
        let news = Message::News(Box::new(answer), Instant::now());
        // If there is no room, the same comes again.
        let is_passed = self.news.try_send(news).is_ok();
        if is_passed {
            *question = next;
        }
        is_passed && has_more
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
                Message::NotDone(why) => app.notice = Some(format!("No effect: {why}.")),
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
        self.output.left();
    }

    fn stood_still(&mut self, time: Duration) {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_distributed::{News, TestInfo, TestStatus};
    use netanvil_proto::live::{Node, Phase, Snapshot};

    /// Has five snapshots, one for each second, and two of them fit into an answer.
    #[derive(Default)]
    struct MadeUp {
        questions: RefCell<Vec<Question>>,
        told: RefCell<Vec<Command>>,
    }

    impl Leader for MadeUp {
        async fn look(&self, question: &Question) -> Result<Answer, String> {
            self.questions.borrow_mut().push(question.clone());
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
                info: TestInfo {
                    id: TestId("t".into()),
                    status: TestStatus::Running,
                    created_at: String::new(),
                    started_at: None,
                    completed_at: None,
                    config_summary: String::new(),
                    error: None,
                    invalid: false,
                    not_stored: None,
                },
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

        async fn tell(&self, command: Command) -> Result<(), String> {
            self.told.borrow_mut().push(command);
            match command {
                Command::Release => Err("nobody holds it".into()),
                _ => Ok(()),
            }
        }
    }

    /// Both sides, with room for that many messages.
    fn connected(room: usize) -> (Remote, Teller) {
        let (sender, news) = sync_channel(room);
        let (wishes, receiver) = flume::unbounded();
        let output = Output::new(Arc::new(Log::new(10)));
        let teller = Teller {
            news: sender,
            wishes: receiver,
            is_open: output.is_open.clone(),
        };
        let remote = Remote {
            news,
            wishes,
            output,
            sight: Sight::default(),
        };
        (remote, teller)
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
        assert_eq!(app.notice.as_deref(), Some("No effect: nobody holds it."));
        view.interrupted(3);
        assert!(tokio::time::timeout(moment, serve).await.is_ok());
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
