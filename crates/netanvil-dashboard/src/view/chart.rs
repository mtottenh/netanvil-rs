//! Charts of what was done or needed (`█`), and what is missing or too much (`░`). Between them
//! can be the wait for a connection (`▒`).

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};

use super::parts::{eighth, heading, legend, row, split, Legend};
use super::{Look, Page};
use crate::fmt;
use crate::model::Moment;

/// How high a column is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bar {
    pub solid: f64,
    /// With the wait for a connection on top of it.
    pub waits: f64,
    /// With the gap on top of both.
    pub whole: f64,
}

pub type Point = Option<Bar>;

impl Bar {
    pub fn new(solid: f64, whole: f64) -> Self {
        Self {
            solid,
            waits: solid,
            whole,
        }
    }

    fn above(self) -> f64 {
        self.whole - self.solid
    }
}

pub struct Series {
    pub points: Vec<Point>,
    /// The column that is looked at.
    pub cursor: Option<usize>,
    /// How much time it is, for the heading.
    pub period: String,
}

/// Width of the numbers at the left.
const AXIS: u16 = 7;

impl Page<'_> {
    /// One column for each interval, the latest at the right. Or the whole test, with
    /// the worst of each stretch of time.
    pub fn series(&self, width: u16, pick: impl Fn(&Moment) -> Point) -> Series {
        let app = self.app;
        let width = usize::from(width.saturating_sub(AXIS).max(1));
        let history = &app.model.history;
        let count = history.len();
        let at = app.index().unwrap_or(0);
        let looks_back = app.back.is_some();
        let (Some(first), Some(last)) = (history.front(), history.back()) else {
            return Series {
                points: vec![None; width],
                cursor: None,
                period: String::new(),
            };
        };
        if app.whole_test && count > width {
            // By time, because of the older intervals only some are kept.
            let (begin, end) = (first.now.at, last.now.at);
            let length = (end - begin).max(1e-3);
            let column = |moment: &Moment| {
                let part = (moment.now.at - begin) / length;
                ((part * width as f64) as usize).min(width - 1)
            };
            let mut points: Vec<Point> = vec![None; width];
            for moment in history.iter() {
                let Some(new) = pick(moment) else { continue };
                let point = &mut points[column(moment)];
                let is_worse = |old: Bar| (new.above(), new.whole) > (old.above(), old.whole);
                if point.is_none_or(is_worse) {
                    *point = Some(new);
                }
            }
            // A stretch between two moments is like the one before.
            for i in 1..width {
                if points[i].is_none() && column(last) > i {
                    points[i] = points[i - 1];
                }
            }
            return Series {
                points,
                cursor: looks_back.then(|| column(&history[at])),
                period: "whole test".into(),
            };
        }
        let end = match looks_back {
            true => (at + width / 2).clamp(width.min(count), count),
            false => count,
        };
        let begin = end.saturating_sub(width);
        let missing = width - (end - begin);
        let mut points = vec![None; missing];
        points.extend(history.range(begin..end).map(&pick));
        let (from, to) = (&history[begin].now, &history[end - 1].now);
        let period = fmt::clock(to.at - from.at + from.interval);
        Series {
            points,
            cursor: looks_back.then(|| at - begin + missing),
            period: match end == count {
                true => format!("last {period}"),
                false => format!("{period} long"),
            },
        }
    }

    /// With a heading above it.
    pub fn chart(
        &self,
        area: Rect,
        buf: &mut Buffer,
        title: &str,
        parts: Option<Legend>,
        chart: Chart,
    ) {
        let more = parts.map_or(Vec::new(), |parts| {
            legend(self.look, area.width, chart.solid, parts)
        });
        let period = chart.series.period.clone();
        heading(self.look, row(area, 0), buf, title, more, &period);
        chart.render(self.look, split(area, 1).1, buf);
    }
}

pub struct Chart {
    pub series: Series,
    pub solid: Style,
    /// `None` = as high as the values.
    pub top: Option<f64>,
    pub number: fn(f64) -> String,
}

/// The next number that is good to read.
fn round_up(n: f64) -> f64 {
    if n <= 0.0 {
        return 1.0;
    }
    let size = 10f64.powf(n.log10().floor());
    let steps = [1.0, 1.2, 1.6, 2.0, 2.4, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0];
    let mut steps = steps.into_iter().map(|step| step * size);
    steps.find(|step| *step >= n * 0.9999).unwrap_or(n)
}

impl Chart {
    pub fn new(series: Series, solid: Style) -> Self {
        Self {
            series,
            solid,
            top: None,
            number: fmt::short,
        }
    }

    fn render(self, look: Look, area: Rect, buf: &mut Buffer) {
        if area.height == 0 || area.width <= AXIS {
            return;
        }
        let height = usize::from(area.height);
        let points = &self.series.points;
        let highest = points.iter().flatten().map(|p| p.whole.max(p.solid));
        let highest = highest.fold(0.0, f64::max);
        let top = self.top.unwrap_or_else(|| round_up(highest * 1.02));
        let is_empty = points.iter().all(Option::is_none);
        // Numbers at the top and in the middle.
        for y in 0..height {
            let label = match y {
                _ if is_empty => String::new(),
                0 => (self.number)(top),
                y if y == height / 2 && height >= 4 => (self.number)(top / 2.0),
                _ => String::new(),
            };
            let text = format!("{label:>5} ┤");
            buf.set_stringn(area.x, area.y + y as u16, text, AXIS.into(), look.dim());
        }
        if is_empty {
            let text = "no figures";
            let room = area.width - AXIS;
            let x = area.x + AXIS + room.saturating_sub(text.len() as u16) / 2;
            let room = usize::from(area.right() - x);
            buf.set_stringn(x, area.y + area.height / 2, text, room, look.dim());
            return;
        }
        for (x, point) in (area.x + AXIS..area.right()).zip(points) {
            if let Some(bar) = *point {
                let bar = Bar {
                    solid: bar.solid / top,
                    waits: bar.waits / top,
                    whole: bar.whole / top,
                };
                self.column(look, area, x, bar, buf);
            }
        }
        let cursor = self
            .series
            .cursor
            .map(|cursor| area.x + AXIS + cursor as u16);
        if let Some(x) = cursor.filter(|x| *x < area.right()) {
            for y in area.top()..area.bottom() {
                let cell = &mut buf[(x, y)];
                cell.set_style(Style::new().add_modifier(Modifier::REVERSED));
            }
        }
    }

    /// With parts of the height.
    fn column(&self, look: Look, area: Rect, x: u16, bar: Bar, buf: &mut Buffer) {
        let Bar {
            solid,
            waits,
            whole,
        } = bar;
        let height = usize::from(area.height);
        let cells = |part: f64| part * height as f64;
        // What does not matter would only be noise.
        let gap = match whole - solid > whole * 0.01 {
            true => whole - solid,
            false => 0.0,
        };
        let (mut full, mut empty, mut tip, mut line) = (cells(solid) as usize, 0, None, None);
        if gap > 0.0 {
            full = cells(solid).round() as usize;
            // Less than half a cell, but it matters: a line where it should be.
            match cells(gap) < 0.5 {
                true => line = Some(full.min(height - 1)),
                false => empty = (cells(whole).round() as usize).saturating_sub(full).max(1),
            }
            full = full.min(line.unwrap_or(height));
        } else {
            let rest = cells(solid) - full as f64;
            let is_seen = solid > 0.0 && full < height && (rest > 0.06 || full == 0);
            tip = is_seen.then(|| eighth(rest));
        }
        // Where the wait for a connection ends. The larger of two parts is always seen.
        let split_at = match empty {
            0 | 1 => full + usize::from(waits - solid > gap / 2.0),
            _ => full + ((waits - solid) / gap * empty as f64).round() as usize,
        };
        let mut put = |from_below: usize, sign: char, style: Style| {
            if from_below < height {
                let y = area.y + (height - 1 - from_below) as u16;
                buf[(x, y)].set_char(sign).set_style(style);
            }
        };
        // Only the edge is bright: the areas are large, and nothing in them is new.
        let edge = if tip.is_some() {
            full
        } else {
            full.saturating_sub(1)
        };
        let body = self.solid.add_modifier(Modifier::DIM);
        (0..full.min(height)).for_each(|i| put(i, '█', if i < edge { body } else { self.solid }));
        let above = |i: usize| match i < split_at {
            true => ('▒', look.waits()),
            false => ('░', look.gap()),
        };
        for i in full..(full + empty).min(height) {
            let (sign, style) = above(i);
            put(i, sign, style);
        }
        if let Some(line) = line {
            put(line, '╌', above(line).1);
        }
        if let Some(tip) = tip {
            put(full, tip, self.solid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drawn(points: Vec<Point>, height: u16) -> Vec<String> {
        let area = Rect::new(0, 0, AXIS + points.len() as u16, height);
        let mut buf = Buffer::empty(area);
        let series = Series {
            points,
            cursor: None,
            period: String::new(),
        };
        let chart = Chart::new(series, Style::new());
        let look = Look::default();
        chart.render(look, area, &mut buf);
        let rows = buf.content().chunks(area.width.into());
        rows.map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect()
    }

    #[test]
    fn a_gap_that_matters_is_always_there() {
        let points = vec![
            Some(Bar::new(100.0, 100.0)),
            Some(Bar::new(50.0, 100.0)),
            // 2% are missing, which is much less than a cell.
            Some(Bar::new(98.0, 100.0)),
            // Less than 1% is noise.
            Some(Bar::new(99.5, 100.0)),
            None,
            Some(Bar::new(0.0, 0.0)),
            Some(Bar::new(1.0, 1.0)),
        ];
        assert_eq!(
            drawn(points, 4),
            [
                "  120 ┤▃ ╌▃   ",
                "      ┤█░██   ",
                "   60 ┤████   ",
                "      ┤████  ▁",
            ]
        );
        assert_eq!(drawn(vec![None; 14], 1), ["      ┤  no figures  "]);
        // No room at all.
        assert_eq!(drawn(Vec::new(), 1), ["       "]);
    }

    /// The larger part is seen, whatever there is room for.
    #[test]
    fn the_wait_for_a_connection_is_between_the_target_and_the_gap() {
        let bar = |solid, waits, whole| {
            Some(Bar {
                solid,
                waits,
                whole,
            })
        };
        let points = vec![
            bar(25.0, 75.0, 100.0),
            bar(25.0, 25.0, 100.0),
            bar(25.0, 100.0, 100.0),
            bar(75.0, 95.0, 100.0),
            bar(75.0, 80.0, 100.0),
        ];
        assert_eq!(
            drawn(points, 5)[1..],
            [
                "      ┤░░▒▒░",
                "   60 ┤▒░▒██",
                "      ┤▒░▒██",
                "      ┤█████",
            ]
        );
    }

    #[test]
    fn numbers_at_the_axis_are_easy_to_read() {
        let tops = [0.0, 0.7, 98.0, 100.1, 2_345.0, 8.1e14].map(round_up);
        assert_eq!(tops, [1.0, 0.8, 100.0, 120.0, 2_400.0, 1e15]);
    }
}
