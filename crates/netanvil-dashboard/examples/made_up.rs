//! Shows the view with a made-up test, to try it without a target or agents.
//!
//! `cargo run -p netanvil-dashboard --example made_up -- worker`
//!
//! With a size, it prints the screen as text and ends. Keys can follow, and seconds
//! that pass: `... -- worker 80x24 enter l +3`

#[path = "../tests/made_up/mod.rs"]
mod made_up;

use std::sync::mpsc::channel;
use std::time::Duration;

use made_up::live::{handle, Event, Live};
use made_up::{MadeUp, TESTS};
use netanvil_dashboard::{view, Action, CtrlC, Dashboard, Key, Look, Setup};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

fn key(name: &str) -> Option<Key> {
    let mut chars = name.chars();
    let first = chars.next()?;
    Some(match (name, chars.next()) {
        ("enter", _) => Key::Enter,
        ("esc", _) => Key::Esc,
        ("tab", _) => Key::Tab,
        ("up", _) => Key::Up,
        ("down", _) => Key::Down,
        ("left", _) => Key::Left,
        ("right", _) => Key::Right,
        ("space", _) => Key::Char(' '),
        (_, None) => Key::Char(first),
        _ => return None,
    })
}

fn print(which: &str, size: &str, keys: &[String]) -> Option<()> {
    let (width, height) = size.split_once('x')?;
    let area = Rect::new(0, 0, width.parse().ok()?, height.parse().ok()?);
    let (mut test, mut app) = MadeUp::at_its_point(which);
    let mut buf = Buffer::empty(area);
    // Once before the keys, because PgUp and PgDn depend on it.
    view::draw(&mut app, Look::default(), area, &mut buf);
    for name in keys {
        if let Some(seconds) = name.strip_prefix('+') {
            (0..seconds.parse().ok()?).for_each(|_| test.step(&mut app));
            continue;
        }
        app.clock += Duration::from_secs(1);
        if let Some(Action::Tell(commands)) = app.key(key(name)?) {
            commands.into_iter().for_each(|command| test.apply(command));
        }
    }
    let mut buf = Buffer::empty(area);
    view::draw(&mut app, Look::default(), area, &mut buf);
    for row in buf.content().chunks(area.width.into()) {
        let row: String = row.iter().map(|cell| cell.symbol()).collect();
        println!("{}", row.trim_end());
    }
    Some(())
}

fn show(which: &str) -> Result<(), String> {
    let (events, happens) = channel();
    let test = Live::new(which, events);
    let setup = Setup {
        about: test.test.about(),
        look: Look::detect(),
        ctrl_c: CtrlC::Interrupt,
        ends: Vec::new(),
        on_panic: Box::new(|_| {}),
    };
    let view = Dashboard::start(setup, test)?;
    handle(libc::SIGINT);
    for event in happens {
        let is_over = matches!(event, Event::Over | Event::Left);
        if is_over || event == Event::Interrupted(2) {
            break;
        }
    }
    drop(view);
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_known = |which: &str| TESTS.iter().any(|(name, ..)| *name == which);
    let shown = match &args[..] {
        [which] if is_known(which) => {
            if let Err(why) = show(which) {
                eprintln!("The view cannot be shown here: {why}.");
                std::process::exit(1);
            }
            Some(())
        }
        [which, size, keys @ ..] if is_known(which) => print(which, size, keys),
        _ => None,
    };
    if shown.is_none() {
        eprintln!("Say which one:");
        for (name, what, _) in TESTS {
            eprintln!("  {name:<9}{what}");
        }
        std::process::exit(2);
    }
}
