//! Who decides about the rate, and what holds it back.

use netanvil_proto::watch::{Control, Limit, Phase, Plan, Snapshot};
use netanvil_types::ControllerType;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use super::parts::*;
use super::Page;
use crate::findings::capital;
use crate::fmt;

/// A value with few digits, whatever it measures.
fn value(value: Option<f64>) -> String {
    fmt::ms(value)
}

fn allowed(limit: &Limit) -> String {
    let allowed = value(limit.allowed);
    match limit.is_lowest && limit.allowed.is_some() {
        true => format!("from {allowed}"),
        false => allowed,
    }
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
            ControllerType::Step => {
                let plan = control.plan.clone().unwrap_or_default();
                self.steps(rest, buf, &plan, now);
            }
            ControllerType::Arbiter => self.adaptive(rest, buf, control, now),
        }
    }

    /// Whether the keys that change the rate do that now.
    fn has_keys(&self) -> bool {
        self.app.may_change && self.app.sends()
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
        if self.has_keys() {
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
        let text = format!(" The rate is fixed at {wants}/s. Nothing changes it by itself.");
        let mut lines: Vec<_> = self.held(now).into_iter().collect();
        lines.push(Line::from(text));
        if self.has_keys() {
            lines.push(Line::from(vec![
                Span::styled(" h", look.key()),
                Span::raw(" holds it at another rate, "),
                Span::styled("p", look.key()),
                Span::raw(" pauses the test."),
            ]));
        }
        self.lines(split(area, 1).1, buf, lines);
    }

    fn steps(&self, area: Rect, buf: &mut Buffer, plan: &Plan, now: &Snapshot) {
        let look = self.look;
        let title = format!("{} steps", fmt::count(plan.count as f64));
        heading(look, row(area, 0), buf, "Control", Vec::new(), &title);
        let (first, body) = split(split(area, 1).1, now.held.iter().count() as u16);
        self.lines(first, buf, self.held(now));
        let current = plan.current.saturating_sub(plan.first);
        let bar = f64::from(area.width.saturating_sub(36).min(60));
        // The current one in the middle, if there are too many.
        let height = usize::from(body.height);
        let offset = current.saturating_sub(height / 2);
        let offset = offset.min(plan.near.len().saturating_sub(height));
        let shown = plan.near.iter().enumerate().skip(offset).take(height);
        let lines = shown.map(|(i, (at, rate))| {
            let (mark, style) = match i == current {
                true => (" ► ", look.bold()),
                false => ("   ", Style::new()),
            };
            let part = (rate / plan.most.max(1.0)).min(1.0);
            let cells = (part * bar).round() as usize;
            let at = at.map_or("–".into(), fmt::clock);
            Line::from(vec![
                Span::styled(mark, look.key()),
                Span::styled(format!("{at:>8}  "), look.dim()),
                Span::styled(format!("{:>12}/s  ", fmt::chosen_rate(*rate, 12)), style),
                Span::styled(LYING.repeat(cells), look.good()),
            ])
        });
        self.lines(body, buf, lines);
        self.scrollbar(body, buf, plan.count, plan.first + offset);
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
        let mut below = vec![Line::default()];
        below.extend(self.held(now));
        if now.held.is_none() && matches!(now.phase, Phase::Warmup | Phase::Running) {
            let text = what_it_does(control, self.app.wanted_before());
            let text = text.into_iter().map(|text| format!("   {text}"));
            below.extend(text.map(Line::from));
        }
        // If there is no room for all of them, the one that matters is still there.
        let all = &control.limits;
        let holds = |limit: &Limit| held_back_by == Some(&limit.name);
        let room = usize::from(body.height).saturating_sub(1 + below.len());
        let shown = match all.len() <= room && control.other_limits == 0 {
            true => all.len(),
            false => room.saturating_sub(1).max(1).min(all.len()),
        };
        let holder = all.iter().position(holds);
        let first = holder.map_or(0, |i| (i + 1).saturating_sub(shown));
        let others = control
            .other_limits
            .saturating_add((all.len() - shown) as u64);
        let mut lines = Vec::new();
        for limit in all.iter().skip(first).take(shown) {
            let holds = holds(limit);
            let used = limit.used();
            let cells = used.map_or(0.0, |used| (used.min(1.0) * bar as f64).round()) as usize;
            let style = if holds { look.warn() } else { look.good() };
            let name = if holds { look.bold() } else { Style::new() };
            let (now, allowed) = (value(limit.now), allowed(limit));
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
        if others > 0 {
            let others = fmt::count(others as f64);
            let text = format!("   and {others} more, which do not hold it back");
            lines.push(Line::from(Span::styled(text, look.dim())));
        }
        lines.extend(below);
        self.lines(split(body, 1).1, buf, lines);
    }
}

/// What the controller has just done, and what it waits for. It does not act at once:
/// it waits whether trouble lasts, and after a change whether that helps. So this must
/// not promise a change that only may come.
fn what_it_does(control: &Control, before: Option<f64>) -> Vec<String> {
    let rate = |rate| fmt::rate(rate, 9);
    let now = control.wants;
    // Less than that may come from rounding.
    let changed = before.filter(|before| (now - before).abs() > 0.001 * before);
    let fell = changed.is_some_and(|before| now < before);
    let rose = changed.is_some_and(|before| now > before);
    let rates = changed.map(|before| (rate(before), rate(now)));
    // What nobody can see is not worth a line.
    let rates = rates.filter(|(before, now)| before != now);
    let last = rates.map(|(before, now)| {
        let what = if fell { "lowered" } else { "raised" };
        format!("It has {what} the rate from {before} to {now}/s.")
    });

    let reason = control.held_back_by.as_deref();
    let limit = reason.and_then(|reason| control.limits.iter().find(|l| l.name == reason));
    let is_over = |limit: &Limit| limit.used().is_some_and(|used| used > 1.0);
    // Such as that no request is answered.
    let other = reason.filter(|_| limit.is_none());
    let next = if control.is_exploring {
        "It is looking for a rate to begin with.".into()
    } else if other.is_some() || control.limits.iter().any(is_over) {
        let what = other.map_or("That is more than allowed.".into(), |other| {
            format!("{}.", capital(other))
        });
        let next = match fell {
            _ if control.least.is_some_and(|least| now <= least) => {
                "The rate cannot get any lower."
            }
            true => "If it lasts, the rate falls again.",
            false => "If it lasts, the rate falls.",
        };
        format!("{what} {next}")
    } else if let Some(secs) = control.no_increase_for {
        format!("No increase for another {secs:.0} s, to see what the last change does.")
    } else if let Some(limit) = limit {
        match limit.is_goal {
            true => "The rate follows that goal.".into(),
            false if rose => "The closer it gets to that limit, the slower it rises.".into(),
            false => "The rate rises again when there is more room under that limit.".into(),
        }
    } else if control.most.is_some_and(|most| now >= most) {
        "It is at the highest rate that is allowed.".into()
    } else {
        "There is room under every limit.".into()
    };
    last.into_iter().chain([next]).collect()
}
