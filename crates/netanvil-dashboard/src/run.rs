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

use netanvil_proto::live::About;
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

    /// SIGINT or Ctrl-C came, for the first time, or `again`. Only with
    /// [`CtrlC::Count`], and also after the view was left. The third one ends the
    /// process without asking anybody.
    fn interrupted(&mut self, again: bool) {
        let _ = again;
    }

    /// Somebody has left the view, or it cannot be shown any more. The test goes on.
    fn left(&mut self) {}

    /// The process was stopped for that long, as with Ctrl-Z.
    fn stood_still(&mut self, time: Duration) {
        let _ = time;
    }

    /// Everything that could not be printed while the view was on the screen, since
    /// the last time.
    fn kept(&mut self) -> Vec<u8> {
        Vec::new()
    }
}

/// Who cares about Ctrl-C, which is a key and no signal in the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtrlC {
    /// The thread handles SIGINT, too: see [`Source::interrupted`].
    Count,
    /// Somebody else handles SIGINT.
    Signal,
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

/// While it exists, the view is there, until somebody leaves it.
pub struct Dashboard {
    thread: Option<JoinHandle<Vec<u8>>>,
    id: i32,
    is_over: Arc<AtomicBool>,
}

/// How often there can be something new on the screen, unless somebody presses keys.
const TICK: Duration = Duration::from_millis(250);
/// Keys that come faster share a picture.
const BETWEEN_KEYS: Duration = Duration::from_millis(30);
/// Who holds Ctrl-C down for a moment has pressed it once.
const ONE_PRESS: Duration = Duration::from_millis(300);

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
        let handlers = Handlers::of_test(&setup.ends, setup.ctrl_c == CtrlC::Count);
        let thread = std::thread::Builder::new().name("netanvil-view".into());
        let thread = thread.spawn(move || {
            signals::block();
            step_back();
            let now = Instant::now();
            let mut app = App::new(setup.about, now);
            app.ctrl_c = match setup.ctrl_c {
                CtrlC::Leave => "leave the view",
                CtrlC::Count | CtrlC::Signal => "stop with a result; again: at once",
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
                interrupts: 0,
                pressed: None,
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
            view.source.kept()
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

    /// The test is over: restore the terminal. Returns everything that was not
    /// printed because of the view.
    pub fn end(mut self) -> Vec<u8> {
        self.finish()
    }

    fn finish(&mut self) -> Vec<u8> {
        let Some(thread) = self.thread.take() else {
            return Vec::new();
        };
        self.is_over.store(true, SeqCst);
        signals::look();
        let kept = thread.join().unwrap_or_default();
        // If the thread could not do it.
        terminal::restore(PATIENCE);
        kept
    }
}

/// After an error or a panic. What was not printed would tell something about it.
impl Drop for Dashboard {
    fn drop(&mut self) {
        let kept = self.finish();
        let _ = io::Write::write_all(&mut io::stderr(), &kept);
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
    interrupts: u32,
    /// When Ctrl-C was pressed the last time.
    pressed: Option<Instant>,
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
        terminal::restore(PATIENCE);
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
                let settles_at = self.parser.settles_at();
                Some(self.next_tick.min(settles_at.unwrap_or(self.next_tick)))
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
            Wake::Interrupt => {
                self.interrupts += 1;
                let again = self.interrupts > 1;
                self.source.interrupted(again);
                self.app.notice = Some(match again {
                    true => "Stopping at once. Ctrl-C again ends without a result.".into(),
                    false => {
                        "Stopping, waiting for the last requests. Ctrl-C again: at once.".into()
                    }
                });
                self.is_new = true;
            }
            Wake::End(signal) => {
                if terminal::restore(PATIENCE) {
                    let _ = terminal::print(&self.source.kept(), PATIENCE);
                }
                signals::end_now(signal);
            }
            Wake::Stop => self.stop(false),
            Wake::GoesOn => {}
            Wake::Look => self.next_tick = self.app.clock,
        }
    }

    fn enter(&mut self) -> io::Result<()> {
        self.terminal.enter()?;
        self.state = State::Shown {
            _handlers: Handlers::of_view(),
        };
        self.is_new = true;
        Ok(())
    }

    /// The view is over, but not the test.
    fn close(&mut self) {
        terminal::restore(PATIENCE);
        if !matches!(self.state, State::Closed) {
            self.state = State::Closed;
            let _ = terminal::print(&self.source.kept(), PATIENCE);
            self.source.left();
        }
    }

    /// Stand still, with the normal screen for whoever types commands meanwhile.
    fn stop(&mut self, everybody: bool) {
        if signals::is_ignored(libc::SIGTSTP) {
            return;
        }
        let begin = Instant::now();
        terminal::restore(PATIENCE);
        let _ = terminal::print(&self.source.kept(), PATIENCE);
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
        for input in inputs {
            self.is_new = true;
            match input {
                Input::Paste(text) => self.app.paste(&text),
                Input::Key(Key::Ctrl('c')) => self.ctrl_c(),
                Input::Key(Key::Ctrl('l')) => self.terminal.forget(),
                Input::Key(Key::Ctrl('z')) => self.stop(true),
                Input::Key(Key::Ctrl('\\')) => signals::send(libc::SIGQUIT),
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
        let now = self.app.clock;
        let is_held = |last| now.saturating_duration_since(last) < ONE_PRESS;
        if self.pressed.is_some_and(is_held) {
            return;
        }
        self.pressed = Some(now);
        match self.ctrl_c {
            CtrlC::Leave => self.close(),
            // The handler counts, so it can end the process if all else fails.
            CtrlC::Count | CtrlC::Signal => signals::send(libc::SIGINT),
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
