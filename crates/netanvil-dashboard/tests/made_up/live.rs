//! A made-up test that goes on by itself.

use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use netanvil_dashboard::{App, Command, Source};

use super::{MadeUp, TESTS};

/// What the program is told by its view.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Told(Command),
    /// How often, up to now.
    Interrupted(u32),
    Left,
    StoodStill(Duration),
    /// The made-up test has ended by itself.
    Over,
}

pub struct Live {
    pub test: MadeUp,
    events: Sender<Event>,
}

impl Live {
    /// Begins where something can be seen.
    pub fn new(which: &str, events: Sender<Event>) -> Self {
        let test = TESTS.iter().find(|(name, ..)| *name == which);
        let seconds = test.expect("one of the made-up tests").2.into();
        let began = Instant::now().checked_sub(Duration::from_secs(seconds));
        let began = began.expect("this computer has run for longer than that");
        Self {
            test: MadeUp::new(which, began),
            events,
        }
    }

    fn say(&self, event: Event) {
        let _ = self.events.send(event);
    }
}

impl Source for Live {
    fn update(&mut self, app: &mut App) -> bool {
        let (clock, mut is_new) = (app.clock, false);
        while self.test.now() + Duration::from_secs(1) <= clock && !self.test.is_over() {
            self.test.step(app);
            is_new = true;
            if self.test.is_over() {
                self.say(Event::Over);
            }
        }
        app.clock = clock;
        is_new
    }

    fn tell(&mut self, command: Command) {
        self.test.apply(command);
        self.say(Event::Told(command));
    }

    fn interrupted(&mut self, times: u32) {
        self.test.apply(Command::Stop);
        self.say(Event::Interrupted(times));
    }

    fn left(&mut self) {
        self.say(Event::Left);
    }

    fn stood_still(&mut self, time: Duration) {
        self.say(Event::StoodStill(time));
    }
}
