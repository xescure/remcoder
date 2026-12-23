use std::fmt::Display;
use std::time::Duration;

use anstyle::{AnsiColor, Style};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Symbols {
    pub done: &'static str,
    pub skipped: &'static str,
    pub failed: &'static str,
    pub warning: &'static str,
    pub removed: &'static str,
    pub working: &'static str,
    pub arrow: &'static str,
    pub times: &'static str,
    pub full: &'static str,
    pub empty: &'static str,
    pub bar: &'static str,
    pub ellipsis: &'static str,
}

pub const UNICODE: Symbols = Symbols {
    done: "✓",
    skipped: "○",
    failed: "✗",
    warning: "▲",
    removed: "−",
    working: "»",
    arrow: "→",
    times: "×",
    full: "█",
    empty: "░",
    bar: "█▌░",
    ellipsis: "…",
};

pub const ASCII: Symbols = Symbols {
    done: "+",
    skipped: "=",
    failed: "x",
    warning: "!",
    removed: "-",
    working: ">",
    arrow: "->",
    times: "x",
    full: "#",
    empty: ".",
    bar: "#>.",
    ellipsis: "~",
};

const LOCALE_VARIABLES_IN_ORDER: [&str; 3] = ["LC_ALL", "LC_CTYPE", "LANG"];

pub fn locale_is_utf8(variable: impl Fn(&str) -> Option<String>) -> bool {
    LOCALE_VARIABLES_IN_ORDER
        .iter()
        .find_map(|name| variable(name).filter(|value| !value.is_empty()))
        .is_some_and(|locale| {
            let locale = locale.to_ascii_lowercase();
            locale.contains("utf-8") || locale.contains("utf8")
        })
}

#[cfg(not(windows))]
pub fn symbols_for_this_terminal() -> Symbols {
    if locale_is_utf8(|name| std::env::var(name).ok()) {
        UNICODE
    } else {
        ASCII
    }
}

#[cfg(windows)]
pub fn symbols_for_this_terminal() -> Symbols {
    ASCII
}

pub const GOOD: Style = AnsiColor::Green.on_default();
pub const BAD: Style = AnsiColor::Red.on_default().bold();
pub const WARN: Style = AnsiColor::Yellow.on_default().bold();
pub const ACCENT: Style = AnsiColor::Cyan.on_default();
pub const REMOVED: Style = AnsiColor::Magenta.on_default();
pub const STRONG: Style = Style::new().bold();
pub const QUIET: Style = Style::new().dimmed();
pub const HEADING: Style = AnsiColor::Green.on_default().bold();
pub const LITERAL: Style = AnsiColor::Cyan.on_default().bold();

pub fn paint(style: Style, text: impl Display) -> String {
    format!("{}{text}{}", style.render(), style.render_reset())
}

pub fn error_label() -> String {
    paint(BAD, "error:")
}

pub fn warning_label() -> String {
    paint(WARN, "warning:")
}

pub fn bytes(count: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut value = count as f64;
    let mut unit = 0;
    while value >= 999.5 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    let name = UNITS[unit];
    if unit == 0 {
        format!("{count} {name}")
    } else if value < 9.995 {
        format!("{value:.2} {name}")
    } else if value < 99.95 {
        format!("{value:.1} {name}")
    } else {
        format!("{value:.0} {name}")
    }
}

pub fn seconds(took: Duration) -> String {
    let seconds = took.as_secs_f64();
    if seconds < 9.95 {
        format!("{seconds:.1} s")
    } else if seconds < 599.5 {
        format!("{seconds:.0} s")
    } else {
        long_time(took)
    }
}

pub fn long_time(took: Duration) -> String {
    let seconds = took.as_secs_f64();
    if seconds < 59.5 {
        return seconds_only(seconds);
    }
    let whole = seconds.round() as u64;
    let (hours, minutes, rest) = (whole / 3600, whole / 60 % 60, whole % 60);
    match (hours, rest) {
        (0, 0) => format!("{minutes} min"),
        (0, _) => format!("{minutes} min {rest} s"),
        _ => format!("{hours} h {minutes} min"),
    }
}

pub fn short_time(took: Duration) -> String {
    let seconds = took.as_secs_f64();
    if seconds < 599.5 {
        seconds_only(seconds)
    } else if seconds < 5970.0 {
        format!("{:.0} min", seconds / 60.0)
    } else {
        format!("{:.1} h", seconds / 3600.0)
    }
}

fn seconds_only(seconds: f64) -> String {
    if seconds < 9.95 {
        format!("{seconds:.1} s")
    } else {
        format!("{seconds:.0} s")
    }
}

pub fn times_smaller(symbols: &Symbols, before: u64, after: u64) -> String {
    let ratio = how_much_smaller(symbols, before, after);
    if let Some(times) = ratio.strip_suffix(" smaller") {
        return times.to_owned();
    }
    ratio
}

pub fn how_much_smaller(symbols: &Symbols, before: u64, after: u64) -> String {
    if before == 0 || after == 0 {
        return String::from("empty");
    }
    let (ratio, direction) = if after <= before {
        (before as f64 / after as f64, "smaller")
    } else {
        (after as f64 / before as f64, "bigger")
    };
    if ratio < 99.95 {
        format!("{ratio:.1}{} {direction}", symbols.times)
    } else {
        format!("{ratio:.0}{} {direction}", symbols.times)
    }
}

pub const GAUGE_CELLS: usize = 10;

pub fn gauge(symbols: &Symbols, before: u64, after: u64) -> String {
    let saved = if before == 0 {
        0.0
    } else {
        (1.0 - after as f64 / before as f64).clamp(0.0, 1.0)
    };
    let full = ((saved * GAUGE_CELLS as f64).round() as usize).min(GAUGE_CELLS);
    format!(
        "{}{}",
        paint(ACCENT, symbols.full.repeat(full)),
        paint(QUIET, symbols.empty.repeat(GAUGE_CELLS - full))
    )
}

pub fn shortened(symbols: &Symbols, text: &str, width: usize) -> String {
    let length = text.chars().count();
    let ellipsis = symbols.ellipsis.chars().count();
    if length <= width || width <= ellipsis {
        return text.to_owned();
    }
    let kept = width - ellipsis;
    let tail = kept / 2;
    let head = kept - tail;
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(length - tail).collect();
    format!("{start}{}{end}", symbols.ellipsis)
}

pub fn padded(text: &str, width: usize) -> String {
    let shown = text.chars().count();
    format!("{text}{}", " ".repeat(width.saturating_sub(shown)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locale(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(known, _)| known == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn the_first_locale_variable_that_is_set_decides_utf8() {
        assert!(locale_is_utf8(locale(&[("LANG", "en_US.UTF-8")])));
        assert!(locale_is_utf8(locale(&[("LC_CTYPE", "C.utf8")])));
        assert!(!locale_is_utf8(locale(&[])));
        assert!(!locale_is_utf8(locale(&[
            ("LC_ALL", "C"),
            ("LANG", "en_US.UTF-8")
        ])));
        assert!(locale_is_utf8(locale(&[
            ("LC_ALL", ""),
            ("LANG", "de_DE.UTF-8")
        ])));
        assert!(!locale_is_utf8(locale(&[("LANG", "POSIX")])));
    }

    #[test]
    fn every_symbol_has_an_ascii_fallback_of_its_own() {
        let ascii = [
            ASCII.done,
            ASCII.skipped,
            ASCII.failed,
            ASCII.warning,
            ASCII.removed,
            ASCII.working,
        ];
        assert!(ascii.iter().all(|symbol| symbol.is_ascii()));
        let mut distinct = ascii.to_vec();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), ascii.len());
        assert!(
            [ASCII.arrow, ASCII.times, ASCII.bar, ASCII.ellipsis]
                .iter()
                .all(|symbol| symbol.is_ascii())
        );
    }

    #[test]
    fn sizes_read_in_three_figures_and_decimal_units() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(1_000), "1.00 kB");
        assert_eq!(bytes(92_412_345), "92.4 MB");
        assert_eq!(bytes(13_600_000), "13.6 MB");
        assert_eq!(bytes(999_600), "1.00 MB");
        assert_eq!(bytes(345_678_901), "346 MB");
        assert_eq!(bytes(2_340_000_000), "2.34 GB");
    }

    #[test]
    fn times_read_in_seconds_then_minutes() {
        let at = Duration::from_secs_f64;
        assert_eq!(seconds(at(4.21)), "4.2 s");
        assert_eq!(seconds(at(41.4)), "41 s");
        assert_eq!(seconds(at(312.0)), "312 s");
        assert_eq!(seconds(at(700.0)), "11 min 40 s");
        assert_eq!(long_time(at(41.4)), "41 s");
        assert_eq!(long_time(at(161.0)), "2 min 41 s");
        assert_eq!(long_time(at(120.2)), "2 min");
        assert_eq!(long_time(at(3725.0)), "1 h 2 min");
    }

    #[test]
    fn times_in_a_row_stay_within_six_characters() {
        let at = Duration::from_secs_f64;
        assert_eq!(short_time(at(4.21)), "4.2 s");
        assert_eq!(short_time(at(599.0)), "599 s");
        assert_eq!(short_time(at(700.0)), "12 min");
        assert_eq!(short_time(at(5960.0)), "99 min");
        assert_eq!(short_time(at(3725.0)), "62 min");
        assert_eq!(short_time(at(6000.0)), "1.7 h");
        assert!(
            [1.0, 59.0, 600.0, 5969.0, 5971.0, 86_000.0]
                .iter()
                .all(|&s| short_time(at(s)).chars().count() <= 6)
        );
    }

    #[test]
    fn a_long_name_keeps_its_start_and_its_end() {
        let name = "deadlock-ranked-match-with-friends.dem";
        assert_eq!(shortened(&UNICODE, name, 16), "deadlock…nds.dem");
        assert_eq!(shortened(&ASCII, name, 16), "deadlock~nds.dem");
        assert_eq!(shortened(&UNICODE, name, 16).chars().count(), 16);
        assert_eq!(shortened(&UNICODE, "a.dem", 16), "a.dem");
    }

    #[test]
    fn the_ratio_says_which_way_and_how_much() {
        assert_eq!(how_much_smaller(&UNICODE, 680, 100), "6.8× smaller");
        assert_eq!(how_much_smaller(&ASCII, 680, 100), "6.8x smaller");
        assert_eq!(how_much_smaller(&ASCII, 100, 110), "1.1x bigger");
        assert_eq!(how_much_smaller(&ASCII, 0, 10), "empty");
        assert_eq!(times_smaller(&UNICODE, 680, 100), "6.8×");
        assert_eq!(times_smaller(&ASCII, 100, 110), "1.1x bigger");
    }

    #[test]
    fn the_gauge_fills_by_what_was_saved_and_reads_without_colour() {
        let plain =
            |before, after| anstream::adapter::strip_str(&gauge(&ASCII, before, after)).to_string();
        assert_eq!(plain(100, 15), "#########.");
        assert_eq!(plain(100, 100), "..........");
        assert_eq!(plain(100, 300), "..........");
        assert_eq!(plain(0, 0), "..........");
    }
}
