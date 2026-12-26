//! Questions before something changes, and the help.

use netanvil_proto::watch::Phase;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Widget};

use super::parts::*;
use super::Look;
use crate::app::{rate_of, App, Question, Resume};
use crate::findings::Word;
use crate::fmt;

fn popup(look: Look, area: Rect, buf: &mut Buffer, title: &str, lines: Vec<Line<'static>>) {
    let widths = lines.iter().map(Line::width);
    let width = widths.max().unwrap_or(0).max(title.len() + 2) as u16 + 4;
    let width = width.min(area.width);
    let height = (lines.len() as u16 + 2).min(area.height);
    let place = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    Clear.render(place, buf);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(look.key())
        .title(Span::styled(
            format!(" {title} "),
            look.bold().fg(Color::Reset),
        ));
    let inner = block.inner(place);
    block.render(place, buf);
    for (y, line) in lines.into_iter().enumerate().take(inner.height.into()) {
        let mut here = from(row(inner, y as u16), 1);
        here.width = here.width.saturating_sub(1);
        clip(line, here.width).render(here, buf);
    }
}

pub fn question(app: &App, look: Look, question: &Question, area: Rect, buf: &mut Buffer) {
    let now = app.latest();
    let nodes = now.map_or(0, |now| now.nodes.len());
    let has_begun = now.is_some_and(|now| now.phase != Phase::Preparing);
    let who = match nodes > 1 {
        true => format!("of the whole test (all {nodes} agents)"),
        false => "of the whole test".into(),
    };
    let (title, text) = match question {
        Question::Pause => (
            "Pause the test?",
            format!("The rate {who} goes to 0. Its time goes on. p goes back to the rate before."),
        ),
        Question::GoOn => (
            "Go on?",
            match app.resume() {
                Resume::Held(rate) => format!(
                    "The rate {who} is held at {}/s again, as before the pause.",
                    fmt::chosen_rate(rate, 16)
                ),
                Resume::From(rate) => format!(
                    "The rate {who} goes on from {}/s, as before the pause.",
                    fmt::rate(rate, 16)
                ),
                Resume::Planned => format!("The rate {who} is again what the test asks for."),
            },
        ),
        Question::Hold(typed) => {
            let typed = rate_of(typed);
            let planned = app.model.planned_rate();
            let is_more = typed.zip(planned).is_some_and(|(typed, most)| typed > most);
            let text = match is_more {
                // The automatic limit follows from the rate of the plan.
                true => "More than was planned. The limit of requests in flight does not grow \
                         with it, and may stop it before that rate."
                    .into(),
                false => format!("Requests/s {who}, until you release it with r."),
            };
            ("Hold the rate", text)
        }
        Question::Release => (
            "Release the rate?",
            format!("The rate {who} is again what the test asks for."),
        ),
        Question::Stop | Question::StopNow if !has_begun => {
            ("Stop the test?", "It has not sent anything yet.".into())
        }
        Question::Stop => (
            "Stop the test?",
            "It waits for the last requests and writes the result.".into(),
        ),
        Question::StopNow => (
            "Stop at once?",
            "Requests on the way are given up. The result is written.".into(),
        ),
    };
    let width = usize::from(area.width).saturating_sub(8).min(56);
    let mut lines: Vec<_> = wrap(&text, width).into_iter().map(Line::from).collect();
    lines.push(Line::default());
    lines.push(match question {
        Question::Hold(typed) => {
            let mut line = vec![
                Span::styled(format!("{typed}▏"), look.bold()),
                Span::raw(meaning_of(typed)),
            ];
            if typed.is_empty() || rate_of(typed).is_some() {
                line.extend([Span::styled("Enter", look.key()), Span::raw(" holds it   ")]);
            }
            line.extend([Span::styled("Esc", look.key()), Span::raw(" no")]);
            Line::from(line)
        }
        _ => Line::from(vec![
            Span::styled("y", look.key()),
            Span::raw(" yes     any other key: no"),
        ]),
    });
    popup(look, area, buf, title, lines);
}

/// What follows the text of a rate that somebody types.
fn meaning_of(typed: &str) -> String {
    let Some(rate) = rate_of(typed) else {
        return match typed.is_empty() {
            true => "/s     ".into(),
            false => "  is not a rate like 1500 or 1.5k   ".into(),
        };
    };
    let rate = fmt::chosen_rate(rate, 16);
    match typed.replace(',', "") == rate.replace(',', "") {
        true => "/s     ".into(),
        false => format!(" = {rate}/s     "),
    }
}

/// The same for a terminal that only has room for one short line.
pub fn short_question(question: &Question) -> String {
    match question {
        Question::Pause => "Pause? y/n".into(),
        Question::GoOn => "Go on? y/n".into(),
        Question::Hold(typed) => match typed.is_empty() || rate_of(typed).is_some() {
            true => format!("Hold at {typed}_/s"),
            false => format!("No rate: {typed}_"),
        },
        Question::Release => "Release? y/n".into(),
        Question::Stop => "Stop? y/n".into(),
        Question::StopNow => "Stop at once? y/n".into(),
    }
}

pub fn help(app: &App, look: Look, area: Rect, buf: &mut Buffer) {
    const WIDTH: usize = 13;
    let key = |key: &str, what: &str| {
        Line::from(vec![
            Span::styled(pad(key, WIDTH), look.key()),
            Span::raw(what.to_string()),
        ])
    };
    let mut lines = vec![
        key("↑ ↓, Enter", "choose something, and open it"),
        key("Esc", "one step back; never leaves the view"),
        key("1 to 6, Tab", "another screen of the same place"),
        key("[ ]", "the agent or thread before, after"),
        key("l", "the log of what is chosen"),
        key("/", "find agents or threads; in the log, search"),
        key("e w i d, f", "level of the log; unfold repeated lines"),
        key("o, z", "another order; charts of the whole test"),
        key("Space, ← →", "stand still, and go through the past"),
        key("b", "back to when the chosen problem began"),
    ];
    if app.may_change {
        lines.extend([
            key("p, h, r", "pause, hold at a rate, release"),
            key("s, S", "stop, stop at once; both write the result"),
        ]);
    }
    lines.push(key("Ctrl-C", app.ctrl_c));
    lines.push(key("q", "leave the view, the test goes on"));
    let word = |word: Word, what: &str| {
        let word = look.word(word);
        let space = " ".repeat(WIDTH.saturating_sub(word.width()));
        Line::from(vec![word, Span::raw(space), Span::raw(what.to_string())])
    };
    let mut waits = word(Word::Waits, "requests wait for a connection or socket");
    // The same in the charts.
    let sign = Span::styled("▒", look.waits());
    let name = format!(" {} ", Word::Waits.text());
    let room = " ".repeat(WIDTH - width_of(&name) - 1);
    waits.spans.splice(
        ..2,
        [
            Span::styled(name, look.trouble(Word::Waits)),
            sign,
            room.into(),
        ],
    );
    lines.extend([
        word(Word::Lost, "an agent does not answer (at first: LOST?)"),
        word(Word::Stuck, "a thread does not report"),
        word(Word::Fails, "more than 5% of the requests fail"),
        word(Word::Slow, "answers take over 5 s, or do not come"),
        word(Word::Late, "requests start more than 1 ms late"),
        waits,
        word(Word::Low, "less is sent than was asked for"),
        Line::from(vec![
            Span::styled(pad("░", WIDTH), look.gap()),
            Span::raw(format!(
                "should not be there; {} is not known",
                fmt::UNKNOWN
            )),
        ]),
    ]);
    popup(look, area, buf, "Help, any key closes it", lines);
}
