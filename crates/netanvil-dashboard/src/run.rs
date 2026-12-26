//! The thread that shows the view.
//!
//! It exists as long as the test does, also when somebody has left the view, because
//! signals are its work, too.

use std::cell::Cell;
use std::ffi::c_int;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::sync_channel;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use netanvil_proto::watch::About;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use crate::app::{Action, App, Command, Key};
use crate::keys::{Input, Parser};
use crate::signals::{self, Handlers, Wake, Wakes};
use crate::terminal::{self, Terminal, PATIENCE};
use crate::view::{self, Look};

/// Where the figures come from, and who takes the commands. All of this is called by
/// the thread of the view.
pub trait Source: Send + 'static {
    /// Take in what is new. Must not wait. Returns whether there was something.
    fn update(&mut self, app: &mut App) -> bool;

    fn tell(&mut self, command: Command);

    /// The process has stopped the test because of a signal, as it has said with
    /// [`received`](crate::received). Also after the view was left.
    fn interrupted(&mut self) {}

    /// Somebody has left the view, or it cannot be shown any more. The test goes on.
    fn left(&mut self) {}

    /// The process was stopped for that long, as with Ctrl-Z.
    fn stood_still(&mut self, time: Duration) {
        let _ = time;
    }

    /// The view comes to the terminal. Nothing else may be printed there from now on.
    fn cover(&mut self) {}

    /// The view is gone from there, for now or for good. What could not be printed
    /// meanwhile has to be printed now, because the process may stop after this.
    fn uncover(&mut self) {}
}

/// Who cares about Ctrl-C, which is a key and no signal in the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtrlC {
    /// It is SIGINT, as it would be without the view. This process gets it at once, handles
    /// it, and says so with [`received`](crate::received). The others in front of the
    /// terminal get it when it ends, with [`interrupt_others`](crate::interrupt_others).
    Interrupt,
    /// It leaves the view.
    Leave,
}

pub struct Setup {
    pub about: About,
    pub look: Look,
    pub ctrl_c: CtrlC,
    /// Signals that end the process as they do without the view, once the terminal is
    /// restored.
    pub ends: Vec<c_int>,
    /// Takes the message of a panic, which would else be printed over the view.
    pub on_panic: Box<dyn Fn(&str) + Send + Sync>,
}

/// While it exists, the view is there, until somebody leaves it. Then the terminal is
/// as it was before.
pub struct Dashboard {
    thread: Option<JoinHandle<()>>,
    id: i32,
    is_over: Arc<AtomicBool>,
}

/// How often there can be something new on the screen, unless somebody presses keys.
const TICK: Duration = Duration::from_millis(250);
/// Keys that come faster share a picture.
const BETWEEN_KEYS: Duration = Duration::from_millis(30);
/// A key that is held down comes again after up to about this time,
const FIRST_REPEAT: Duration = Duration::from_millis(700);
/// and from then on more often than that. Nobody presses a key much faster.
const REPEAT: Duration = Duration::from_millis(150);
/// Whoever still holds it down after that long, or hammers on it, means it again.
const LONG_PRESS: Duration = Duration::from_secs(2);

/// Tells apart whether somebody presses a key again or still holds it down. A terminal
/// sends the same for both.
#[derive(Default)]
struct Presses {
    /// When it came the last time, whatever that was.
    last: Option<Instant>,
    /// When it counted the last time.
    counted: Option<Instant>,
    /// It came again after so long that this can be either. If the key is held down, the
    /// next one follows soon.
    is_open: bool,
}

impl Presses {
    /// The key came. Returns how often that counts, together with [`settle`](Self::settle).
    fn press(&mut self, now: Instant) -> u32 {
        let settled = u32::from(self.settle(now));
        self.is_open = false;
        let since = |time: Instant| now.saturating_duration_since(time);
        let counts = match self.last.replace(now).map(since) {
            Some(gap) if gap < REPEAT => self.counted.is_none_or(|t| since(t) >= LONG_PRESS),
            Some(gap) if gap < FIRST_REPEAT => {
                self.is_open = true;
                false
            }
            _ => true,
        };
        if counts {
            self.counted = Some(now);
        }
        settled + u32::from(counts)
    }

    /// When it is known that the last one was a press of its own.
    fn settles_at(&self) -> Option<Instant> {
        self.last.filter(|_| self.is_open).map(|last| last + REPEAT)
    }

    /// Whether that is so by now, and was not before.
    fn settle(&mut self, now: Instant) -> bool {
        let is_settled = self.settles_at().is_some_and(|at| at <= now);
        if is_settled {
            self.is_open = false;
            self.counted = self.last;
        }
        is_settled
    }
}

impl Dashboard {
    /// Show it. The error says why that is not possible here, and then nothing has
    /// changed.
    pub fn start(setup: Setup, source: impl Source) -> Result<Self, String> {
        let terminal = Terminal::open()?;
        let wakes = Wakes::new().map_err(|e| e.to_string())?;
        let is_over = Arc::new(AtomicBool::new(false));
        let over = is_over.clone();
        let (started, starts) = sync_channel(1);
        catch_panics(setup.on_panic);
        let handlers = Handlers::of_test(&setup.ends);
        let thread = std::thread::Builder::new().name("netanvil-view".into());
        let thread = thread.spawn(move || {
            signals::block();
            step_back();
            let now = Instant::now();
            let mut app = App::new(setup.about, now);
            app.ctrl_c = match setup.ctrl_c {
                CtrlC::Leave => "leave the view",
                CtrlC::Interrupt if signals::is_ignored(libc::SIGINT) => {
                    "nothing here: this was started to ignore it"
                }
                CtrlC::Interrupt => "stop with a result; again: at once",
            };
            let mut view = View {
                app,
                look: setup.look,
                ctrl_c: setup.ctrl_c,
                source,
                terminal,
                parser: Parser::default(),
                wakes,
                state: State::Away,
                is_covered: false,
                interrupts: 0,
                presses: Presses::default(),
                next_tick: now,
                drawn: now,
                is_new: true,
                shown: (Rect::default(), (0, 0)),
                _handlers: handlers,
            };
            let entered = view.enter().map_err(|e| format!("the terminal: {e}"));
            let is_there = entered.is_ok();
            let _ = started.send((id_of_this_thread(), entered));
            if is_there {
                view.run(&over);
            }
            view.uncover();
        });
        let thread = thread.map_err(|e| e.to_string())?;
        let (id, entered) = starts.recv().map_err(|_| "it did not start")?;
        entered?;
        Ok(Self {
            thread: Some(thread),
            id,
            is_over,
        })
    }

    /// The thread, for whoever knows which CPUs are free.
    pub fn thread_id(&self) -> i32 {
        self.id
    }
}

impl Drop for Dashboard {
    fn drop(&mut self) {
        self.is_over.store(true, SeqCst);
        signals::look();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // If the thread could not do it.
        terminal::restore(PATIENCE);
    }
}

/// This thread is less important than everything else here, whoever has started it.
fn step_back() {
    #[cfg(target_os = "linux")]
    // SAFETY: the pointer is valid. Both only change this thread.
    unsafe {
        let normal = libc::sched_param { sched_priority: 0 };
        libc::sched_setscheduler(0, libc::SCHED_OTHER, &normal);
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }
}

fn id_of_this_thread() -> i32 {
    #[cfg(target_os = "linux")]
    // SAFETY: it only returns a number.
    let id = unsafe { libc::gettid() };
    #[cfg(not(target_os = "linux"))]
    let id = 0;
    id
}

thread_local! {
    static IS_VIEW: Cell<bool> = const { Cell::new(false) };
    static PANICS: Cell<u32> = const { Cell::new(0) };
}

/// Keep messages of panics from the screen, as long as the view is there.
fn catch_panics(report: Box<dyn Fn(&str) + Send + Sync>) {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        let count = PANICS.with(|panics| {
            panics.set(panics.get() + 1);
            panics.get()
        });
        // The second one in a thread may end the process at once, before anybody
        // could print anything.
        if IS_VIEW.with(Cell::get) || count > 1 {
            terminal::restore(PATIENCE);
        }
        match terminal::is_shown() {
            true => report(&panic.to_string()),
            false => before(panic),
        }
    }));
}

enum State {
    Shown {
        _handlers: Handlers,
    },
    /// The process was stopped, and is not in the foreground again.
    Away,
    Closed,
}

struct View<S> {
    app: App,
    look: Look,
    ctrl_c: CtrlC,
    source: S,
    terminal: Terminal,
    parser: Parser,
    wakes: Wakes,
    state: State,
    /// Between [`Source::cover`] and [`Source::uncover`].
    is_covered: bool,
    interrupts: u32,
    /// Of Ctrl-C.
    presses: Presses,
    /// When to look for news again.
    next_tick: Instant,
    /// When the last picture was drawn.
    drawn: Instant,
    /// There is something that is not in the last picture.
    is_new: bool,
    /// Size of that picture, and the times in it, which change without any news.
    shown: (Rect, (i64, i64)),
    _handlers: Handlers,
}

impl<S: Source> View<S> {
    fn run(&mut self, is_over: &AtomicBool) {
        IS_VIEW.with(|is_view| is_view.set(true));
        while !is_over.load(SeqCst) {
            self.wait();
            if is_over.load(SeqCst) {
                break;
            }
            // Nothing in here may end the test. A panic has restored the terminal.
            match catch_unwind(AssertUnwindSafe(|| self.work())) {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => self.close(),
            }
        }
        if let (State::Shown { .. }, CtrlC::Interrupt) = (&self.state, self.ctrl_c) {
            self.last_keys();
        }
    }

    /// The test is over. Whoever has pressed Ctrl-C just now means the script as well that
    /// runs it, and without the view, that would have got it.
    fn last_keys(&mut self) {
        let mut buf = [0; 4096];
        let now = Instant::now();
        let keys = self
            .parser
            .feed(self.terminal.read(&mut buf).unwrap_or_default(), now);
        if keys.contains(&Input::Key(Key::Ctrl('c'))) && self.presses.press(now) > 0 {
            signals::interrupt();
        }
    }

    /// Give the terminal back.
    fn uncover(&mut self) {
        terminal::restore(PATIENCE);
        if std::mem::take(&mut self.is_covered) {
            self.source.uncover();
        }
    }

    fn wait(&mut self) {
        let fd = |fd, events| libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let mut wanted = vec![fd(self.wakes.fd(), libc::POLLIN)];
        let until = match self.state {
            State::Closed => None,
            State::Away => Some(self.next_tick),
            State::Shown { .. } => {
                let more = match self.terminal.is_behind() {
                    true => libc::POLLOUT,
                    false => 0,
                };
                wanted.push(fd(self.terminal.fd(), libc::POLLIN | more));
                let settle = [self.parser.settles_at(), self.presses.settles_at()];
                settle.into_iter().flatten().chain([self.next_tick]).min()
            }
        };
        let now = Instant::now();
        let time = until.map(|until| until.saturating_duration_since(now));
        terminal::poll(&mut wanted, time);
    }

    /// An error means that the terminal is gone.
    fn work(&mut self) -> io::Result<()> {
        self.app.clock = Instant::now();
        for wake in self.wakes.read() {
            self.wake_up(wake);
        }
        if matches!(self.state, State::Away) && self.terminal.is_ours() {
            self.enter()?;
        }
        if let State::Shown { .. } = self.state {
            self.keys()?;
        }
        let is_tick = self.app.clock >= self.next_tick;
        if is_tick && !matches!(self.state, State::Closed) {
            self.next_tick = self.app.clock + TICK;
            self.is_new |= self.source.update(&mut self.app);
        }
        if let State::Shown { .. } = self.state {
            self.draw(is_tick)?;
        }
        Ok(())
    }

    fn wake_up(&mut self, wake: Wake) {
        match wake {
            Wake::Interrupted => {
                self.source.interrupted();
                self.interrupts += 1;
                self.app.notify(match self.interrupts {
                    1 => "Stopping, waiting for the last requests. Ctrl-C again: at once.",
                    _ => "Stopping at once. Ctrl-C again ends without a result.",
                });
                self.is_new = true;
            }
            Wake::Terminated => {
                self.source.interrupted();
                self.close();
            }
            Wake::End(signal) => {
                self.uncover();
                signals::end_now(signal);
            }
            Wake::Stop => self.stop(false),
            Wake::GoesOn => {}
            Wake::Look => self.next_tick = self.app.clock,
        }
    }

    fn enter(&mut self) -> io::Result<()> {
        self.source.cover();
        self.is_covered = true;
        self.terminal.enter()?;
        self.state = State::Shown {
            _handlers: Handlers::of_view(),
        };
        self.is_new = true;
        Ok(())
    }

    /// The view is over, but not the test.
    fn close(&mut self) {
        self.uncover();
        if !matches!(self.state, State::Closed) {
            self.state = State::Closed;
            self.source.left();
        }
    }

    /// Stand still, with the normal screen for whoever types commands meanwhile.
    fn stop(&mut self, everybody: bool) {
        if signals::is_ignored(libc::SIGTSTP) {
            return;
        }
        let begin = Instant::now();
        self.uncover();
        let came = signals::stop(&self.wakes, everybody);
        self.app.clock = Instant::now();
        if came.contains(&Wake::GoesOn) {
            self.source.stood_still(begin.elapsed());
        }
        self.state = State::Away;
        for wake in came {
            self.wake_up(wake);
        }
    }

    fn keys(&mut self) -> io::Result<()> {
        let mut buf = [0; 4096];
        let read = self.terminal.read(&mut buf)?;
        let mut inputs = match read {
            [] => Vec::new(),
            read => self.parser.feed(read, self.app.clock),
        };
        inputs.extend(self.parser.settle(self.app.clock));
        if self.presses.settle(self.app.clock) {
            self.ctrl_c();
        }
        for input in inputs {
            self.is_new = true;
            match input {
                Input::Paste(text) => self.app.paste(&text),
                Input::Key(Key::Ctrl('c')) => {
                    for _ in 0..self.presses.press(self.app.clock) {
                        self.ctrl_c();
                    }
                }
                Input::Key(Key::Ctrl('l')) => self.terminal.forget(),
                Input::Key(Key::Ctrl('z')) => self.stop(true),
                Input::Key(Key::Ctrl('\\')) => signals::send_to_all(libc::SIGQUIT),
                Input::Key(key) => match self.app.key(key) {
                    Some(Action::Leave) => self.close(),
                    Some(Action::Tell(commands)) => {
                        let source = &mut self.source;
                        commands.into_iter().for_each(|c| source.tell(c));
                    }
                    None => {}
                },
            }
            // What was typed after that is for somebody else.
            if !matches!(self.state, State::Shown { .. }) {
                break;
            }
        }
        Ok(())
    }

    fn ctrl_c(&mut self) {
        match self.ctrl_c {
            CtrlC::Leave => self.close(),
            CtrlC::Interrupt => signals::interrupt(),
        }
    }

    fn draw(&mut self, is_tick: bool) -> io::Result<()> {
        self.terminal.send()?;
        if self.terminal.is_behind() {
            // This goes on when it takes more, and then with the latest state.
            return Ok(());
        }
        let now = self.app.clock;
        let next = self.drawn + BETWEEN_KEYS;
        if !is_tick && now < next {
            if self.is_new {
                self.next_tick = self.next_tick.min(next);
            }
            return Ok(());
        }
        let model = &self.app.model;
        let time = model.time(now).unwrap_or_default().floor() as i64;
        let age = model.age(now).unwrap_or_default().round() as i64;
        let times = (time, age);
        let shown = (self.terminal.area(), times);
        if self.is_new || self.shown != shown {
            let mut screen = Buffer::empty(shown.0);
            view::draw(&mut self.app, self.look, shown.0, &mut screen);
            self.terminal.draw(screen);
            (self.shown, self.drawn, self.is_new) = (shown, now, false);
        }
        self.terminal.send()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When a key counts that comes at these times, in milliseconds, for somebody who
    /// waits as [`View::wait`] does.
    fn counted(times: impl IntoIterator<Item = u64>) -> Vec<u64> {
        let begin = Instant::now();
        let (mut presses, mut counted) = (Presses::default(), Vec::new());
        let ms = |time: Instant| time.duration_since(begin).as_millis() as u64;
        let settle = |presses: &mut Presses| {
            let at = presses.settles_at()?;
            assert!(presses.settle(at) && !presses.settle(at));
            Some(ms(at))
        };
        for time in times {
            let time = begin + Duration::from_millis(time);
            if presses.settles_at().is_some_and(|at| at < time) {
                counted.extend(settle(&mut presses));
            }
            counted.extend((0..presses.press(time)).map(|_| ms(time)));
        }
        counted.extend(settle(&mut presses));
        counted
    }

    /// The usual settings are 0.25 to 0.66 s until it comes again, and then 11 to 33
    /// times a second.
    #[test]
    fn a_key_that_is_held_down_is_pressed_once() {
        for first in [250, 375, 500, 660] {
            for pace in [30, 33, 40, 92] {
                let held = |time| {
                    let more = (first..time).step_by(pace);
                    counted([0].into_iter().chain(more))
                };
                for time in [1, first + 100, 1_200, 1_950] {
                    assert_eq!(held(time), [0], "{first} {pace} {time}");
                }
                // Nobody can tell this from two presses.
                assert_eq!(held(first + 1).len(), 2);
                // Somebody who does not let go.
                let long = held(4_200);
                assert_eq!(long.len(), 3, "{first} {pace}: {long:?}");
                assert!((2_000..2_100).contains(&long[1]), "{long:?}");
            }
        }
    }

    #[test]
    fn every_press_counts_however_fast_they_come() {
        for pace in [150, 200, 350, 500, 650, 750, 3_000] {
            let presses = |count: u64| counted((0..count).map(|i| i * pace));
            for count in 1..5 {
                let counted = presses(count);
                assert_eq!(counted.len() as u64, count, "every {pace} ms");
                // Whoever waits for an answer does not wait for long.
                let last = counted.last().unwrap();
                assert!(last - (count - 1) * pace <= 150, "{counted:?}");
            }
        }
        // Nor this from a key that is held down.
        assert_eq!(counted((0..40).map(|i| i * 100)), [0, 2_000]);
        // After that one was let go, it counts at once.
        let again = [0, 500, 530, 560, 1_400, 1_700];
        assert_eq!(counted(again), [0, 1_400, 1_850]);
    }

    /// The thread of the view has the lowest priority.
    #[test]
    fn presses_count_for_somebody_who_comes_late() {
        let begin = Instant::now();
        let mut presses = Presses::default();
        let mut press = |ms| presses.press(begin + Duration::from_millis(ms));
        assert_eq!([press(0), press(300), press(1_300)], [1, 0, 2]);
    }
}
