//! Who decides about the rate, and what holds it back.

use netanvil_proto::live::{Control, Limit, Secs, Snapshot};
use netanvil_types::ControllerType;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use super::parts::*;
use super::Page;
use crate::fmt;

/// How much of a limit is used, if it is one.
fn used(limit: &Limit) -> Option<f64> {
    let allowed = limit.allowed.filter(|allowed| *allowed > 0.0)?;
    Some(limit.now? / allowed)
}

/// A value with few digits, whatever it measures.
fn value(value: Option<f64>) -> String {
    fmt::ms(value)
}

impl Page<'_> {
    pub fn control(&self, area: Rect, buf: &mut Buffer) {
        let app = self.app;
        let (top, rest) = split(area, (area.height / 2).max(6));
        self.rate_chart(top, buf);
        let rest = if area.height >= 30 {
            split(rest, 1).1
        } else {
            rest
        };
        let Some(now) = app.now() else { return };
        let Some(control) = &now.control else {
            heading(self.look, row(rest, 0), buf, "Control", Vec::new(), "");
            Span::styled("   not known yet", self.look.dim()).render(row(rest, 1), buf);
            return;
        };
        match control.kind {
            ControllerType::Static => self.fixed(rest, buf, control, now),
            ControllerType::Step => self.steps(rest, buf, control, now),
            ControllerType::Arbiter => self.adaptive(rest, buf, control, now),
        }
    }

    /// That somebody holds the rate is more important than what the plan is.
    fn held(&self, now: &Snapshot) -> Option<Line<'static>> {
        let look = self.look;
        let what = match now.held? {
            0.0 => "The test is paused by hand.".into(),
            rate => format!(
                "Somebody holds the rate at {}/s.",
                fmt::chosen_rate(rate, 16)
            ),
        };
        let mut line = vec![Span::raw(" "), Span::styled(what, look.bold())];
        if self.app.may_change {
            line.push(Span::raw("  "));
            line.push(Span::styled("r", look.key()));
            line.push(Span::raw(" releases it."));
        }
        Some(Line::from(line))
    }

    fn lines(&self, area: Rect, buf: &mut Buffer, lines: impl IntoIterator<Item = Line<'static>>) {
        for (y, line) in lines.into_iter().enumerate() {
            clip(line, area.width).render(row(area, y as u16), buf);
        }
    }

    fn fixed(&self, area: Rect, buf: &mut Buffer, control: &Control, now: &Snapshot) {
        let look = self.look;
        heading(look, row(area, 0), buf, "Control", Vec::new(), "fixed rate");
        let wants = fmt::chosen_rate(control.wants, 16);
        let text = format!(" The rate is fixed at {wants}/s. Nothing changes it but you.");
        let mut lines: Vec<_> = self.held(now).into_iter().collect();
        lines.push(Line::from(text));
        if self.app.may_change {
            lines.push(Line::from(vec![
                Span::styled(" h", look.key()),
                Span::raw(" holds it at another rate, "),
                Span::styled("p", look.key()),
                Span::raw(" pauses the test."),
            ]));
        }
        self.lines(split(area, 1).1, buf, lines);
    }

    fn steps(&self, area: Rect, buf: &mut Buffer, control: &Control, now: &Snapshot) {
        let look = self.look;
        let steps = &control.steps;
        let title = format!("{} steps", steps.len());
        heading(look, row(area, 0), buf, "Control", Vec::new(), &title);
        let (first, body) = split(split(area, 1).1, now.held.iter().count() as u16);
        self.lines(first, buf, self.held(now));
        let current = steps.iter().rposition(|(at, _)| *at <= now.at);
        let most = steps.iter().map(|step| step.1).fold(1.0, f64::max);
        let bar = f64::from(area.width.saturating_sub(36).min(60));
        // The current one in the middle, if there are too many.
        let height = usize::from(body.height);
        let offset = current.unwrap_or(0).saturating_sub(height / 2);
        let offset = offset.min(steps.len().saturating_sub(height));
        let shown = steps.iter().enumerate().skip(offset).take(height);
        let lines = shown.map(|(i, (at, rate))| {
            let is_current = Some(i) == current;
            let (mark, style) = match is_current {
                true => (" ► ", look.bold()),
                false => ("   ", Style::new()),
            };
            let cells = (rate / most * bar).round() as usize;
            Line::from(vec![
                Span::styled(mark, look.key()),
                Span::styled(format!("{:>8}  ", fmt::clock(*at)), look.dim()),
                Span::styled(format!("{:>12}/s  ", fmt::chosen_rate(*rate, 12)), style),
                Span::styled(LYING.repeat(cells), look.good()),
            ])
        });
        self.lines(body, buf, lines);
        self.scrollbar(body, buf, steps.len(), offset);
    }

    fn adaptive(&self, area: Rect, buf: &mut Buffer, control: &Control, now: &Snapshot) {
        let look = self.look;
        let rate = |rate: Option<f64>| fmt::known(rate, |rate| fmt::chosen_rate(rate, 11));
        let bounds = format!(
            "adaptive, {} to {}/s",
            rate(control.least),
            rate(control.most)
        );
        heading(look, row(area, 0), buf, "Limits", Vec::new(), &bounds);
        let body = split(area, 1).1;
        let names = control.limits.iter().map(|limit| width_of(&limit.name));
        let names = names.max().unwrap_or(0).clamp(16, 28);
        let head = format!("   {:<names$}{:>9}{:>9}", "", "now", "allowed");
        Span::styled(head, look.dim()).render(row(body, 0), buf);
        let bar = usize::from(area.width).saturating_sub(names + 46).min(40);
        let held_back_by = control
            .held_back_by
            .as_deref()
            .filter(|_| now.held.is_none());
        let mut lines = Vec::new();
        for limit in &control.limits {
            let holds = held_back_by == Some(&limit.name);
            let used = used(limit).filter(|_| !limit.is_goal);
            let cells = used.map_or(0.0, |used| (used.min(1.0) * bar as f64).round()) as usize;
            let style = if holds { look.warn() } else { look.good() };
            let name = if holds { look.bold() } else { Style::new() };
            let (now, allowed) = (value(limit.now), value(limit.allowed));
            let mut line = vec![
                Span::styled(if holds { " ► " } else { "   " }, look.warn()),
                Span::styled(pad(&limit.name, names), name),
                Span::raw(format!("{now:>9}{allowed:>9} {:<3}", limit.unit)),
            ];
            match limit.is_goal {
                true => line.push(Span::styled("a goal to reach", look.dim())),
                false => line.extend([
                    Span::styled(LYING.repeat(cells), style),
                    Span::styled("·".repeat(bar - cells), look.dim()),
                    Span::raw(format!(" {:>5}", fmt::known(used, fmt::part))),
                ]),
            }
            if holds {
                line.push(Span::styled("  holds it back", look.bold()));
            }
            lines.push(Line::from(line));
        }
        lines.push(Line::default());
        lines.extend(self.held(now));
        if now.held.is_none() {
            let text = what_it_does(control, held_back_by);
            lines.push(Line::from(format!("   {text}")));
        }
        self.lines(split(body, 1).1, buf, lines);
    }
}

fn what_it_does(control: &Control, held_back_by: Option<&str>) -> String {
    let limit = |reason: &str| control.limits.iter().find(|limit| limit.name == reason);
    let wait = control.no_increase_for.map(|secs: Secs| {
        format!("No increase for another {secs:.0} s, to see what the last change does.")
    });
    match (control.is_exploring, wait, held_back_by) {
        (true, ..) => "It is looking for a rate to begin with.".into(),
        (_, Some(wait), _) => wait,
        (_, None, Some(reason)) => match limit(reason) {
            Some(limit) if used(limit).is_some_and(|used| used > 1.0) => {
                "That is more than allowed, so the rate falls.".into()
            }
            Some(_) => "The rate stays until there is more room under that limit.".into(),
            None => format!("Held back by {reason}."),
        },
        (_, None, None) if control.most.is_some_and(|most| control.wants >= most) => {
            "It is at the highest rate that is allowed.".into()
        }
        (_, None, None) => "There is room under every limit, so the rate rises.".into(),
    }
}
