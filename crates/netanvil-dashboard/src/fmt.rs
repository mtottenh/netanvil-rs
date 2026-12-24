//! Numbers for people.

pub const UNKNOWN: &str = "–";

/// `94,180`
pub fn count(n: f64) -> String {
    let digits = format!("{:.0}", n.max(0.0));
    let mut text = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            text.push(',');
        }
        text.push(c);
    }
    text
}

/// The same, or shorter if it needs more than `width` characters.
pub fn count_in(n: f64, width: u16) -> String {
    let text = count(n);
    match text.len() <= usize::from(width) {
        true => text,
        false => short(n),
    }
}

/// Events per second: a few still matter.
pub fn per_sec(n: f64) -> String {
    match n {
        n if n <= 0.0 => "0".into(),
        n if n < 0.05 => "<0.1".into(),
        n if n < 10.0 => format!("{n:.1}"),
        n => count_in(n, 10),
    }
}

/// `94.2k`, never more than six characters.
pub fn short(n: f64) -> String {
    const UNITS: [(f64, &str); 5] = [(1e15, "P"), (1e12, "T"), (1e9, "G"), (1e6, "M"), (1e3, "k")];
    match UNITS.iter().find(|(size, _)| n >= *size * 0.9995) {
        Some((size, unit)) if n / size >= 99.95 => format!("{:.0}{unit}", n / size),
        Some((size, unit)) => {
            let text = format!("{:.1}", n / size);
            format!("{}{unit}", text.trim_end_matches(".0"))
        }
        None if n > 0.0 && n < 10.0 => format!("{n:.1}"),
        None => format!("{:.0}", n.max(0.0)),
    }
}

pub fn known(n: Option<f64>, how: impl Fn(f64) -> String) -> String {
    n.map_or(UNKNOWN.into(), how)
}

/// Milliseconds, without the unit.
pub fn ms(n: Option<f64>) -> String {
    known(n, |n| match n {
        n if n <= 0.0 => "0".into(),
        n if n < 0.01 => "<0.01".into(),
        n if n < 1.0 => format!("{n:.2}"),
        n if n < 10.0 => format!("{n:.1}"),
        n => count_in(n, 7),
    })
}

/// `38%`. Something is never rounded to nothing.
pub fn part(n: f64) -> String {
    match n * 100.0 {
        p if p <= 0.0 => "0%".into(),
        p if p < 0.01 => "<0.01%".into(),
        p if p < 1.0 => format!("{p:.2}%"),
        p if p < 10.0 => format!("{p:.1}%"),
        p if (99.0..99.95).contains(&p) => format!("{p:.1}%"),
        p => format!("{}%", count_in(p, 6)),
    }
}

/// `4:12`
pub fn clock(secs: f64) -> String {
    let sign = if secs <= -1.0 { "-" } else { "" };
    let secs = secs.abs() as u64;
    match secs / 3600 {
        0 => format!("{sign}{}:{:02}", secs / 60, secs % 60),
        h => format!("{sign}{h}:{:02}:{:02}", secs / 60 % 60, secs % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_stay_short_and_true() {
        assert_eq!(count(1234567.4), "1,234,567");
        assert_eq!((count(-3.0), count(999.6)), ("0".into(), "1,000".into()));
        assert_eq!(count_in(9_999_999.0, 9), "9,999,999");
        assert_eq!(count_in(12_345_678.0, 9), "12.3M");
        let short: Vec<_> = [0.0, 3.21, 950.0, 999.7, 99_960.0, 2e6, 1e15, 9.9e15]
            .map(short)
            .into();
        assert_eq!(short, ["0", "3.2", "950", "1k", "100k", "2M", "1P", "9.9P"]);
        assert_eq!(
            [0.0, 0.01, 7.26, 1e4].map(per_sec),
            ["0", "<0.1", "7.3", "10,000"]
        );
        let ms: Vec<_> = [0.0, 0.001, 0.123, 7.26, 1234.5, 1e9]
            .map(|n| ms(Some(n)))
            .into();
        assert_eq!(ms, ["0", "<0.01", "0.12", "7.3", "1,234", "1G"]);
        assert_eq!(super::ms(None), "–");
    }

    #[test]
    fn a_part_is_not_rounded_to_nothing() {
        let parts = [0.0, 1e-6, 0.0002, 0.051, 0.31, 0.9984, 0.9999, 1.0, 12.0].map(part);
        let expected = [
            "0%", "<0.01%", "0.02%", "5.1%", "31%", "99.8%", "100%", "100%", "1,200%",
        ];
        assert_eq!(parts, expected);
    }

    #[test]
    fn times_can_be_before_the_start() {
        let clocks = [0.4, 59.9, 3_661.0, -0.4, -5.2].map(clock);
        assert_eq!(clocks, ["0:00", "0:59", "1:01:01", "0:00", "-0:05"]);
    }
}
