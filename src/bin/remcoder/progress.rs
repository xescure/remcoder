use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::look::{ACCENT, QUIET, STRONG, Symbols, bytes, long_time, paint, seconds};

const REDRAW_EVERY: Duration = Duration::from_millis(250);
const WIDEST_BAR: usize = 24;
const NARROWEST_BAR: usize = 6;
const SPARE_COLUMNS: usize = 1;
const SPARE_ROWS: usize = 1;
const WHEN_THE_SIZE_IS_UNKNOWN: (usize, usize) = (24, 80);
const ERASE_FROM_THE_BOARD_DOWN: &str = "\r\x1b[J";

pub struct Board {
    shared: Arc<Shared>,
    ticker: Mutex<Option<JoinHandle<()>>>,
}

pub struct InFlight {
    shared: Arc<Shared>,
    id: u64,
}

struct Shared {
    state: Mutex<State>,
    stop: Condvar,
}

struct State {
    drawn: bool,
    stopped: bool,
    flights: Vec<Flight>,
    next_id: u64,
    overall: Option<Overall>,
    worked_bytes: u64,
    started: Instant,
    symbols: Symbols,
    coloured: bool,
}

struct Flight {
    id: u64,
    name: String,
    doing: String,
    started: Instant,
}

struct Overall {
    files: usize,
    finished: usize,
    total: u64,
    done: u64,
    expected_end: Option<Instant>,
    noun: &'static str,
}

struct Paint {
    coloured: bool,
}

impl Paint {
    fn with(&self, style: anstyle::Style, text: impl std::fmt::Display) -> String {
        if self.coloured {
            paint(style, text)
        } else {
            text.to_string()
        }
    }
}

impl Board {
    pub fn new(
        drawn: bool,
        files: usize,
        total_bytes: u64,
        noun: &'static str,
        symbols: Symbols,
        coloured: bool,
    ) -> Board {
        let overall = (files > 1).then_some(Overall {
            files,
            finished: 0,
            total: total_bytes,
            done: 0,
            expected_end: None,
            noun,
        });
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                drawn,
                stopped: false,
                flights: Vec::new(),
                next_id: 0,
                overall,
                worked_bytes: 0,
                started: Instant::now(),
                symbols,
                coloured,
            }),
            stop: Condvar::new(),
        });
        let ticker = drawn.then(|| {
            let shared = Arc::clone(&shared);
            thread::spawn(move || shared.tick_until_stopped())
        });
        let board = Board {
            shared,
            ticker: Mutex::new(ticker),
        };
        board.shared.state().redraw();
        board
    }

    pub fn start(&self, name: &str) -> InFlight {
        let mut state = self.shared.state();
        let id = state.next_id;
        state.next_id += 1;
        state.flights.push(Flight {
            id,
            name: name.to_owned(),
            doing: String::new(),
            started: Instant::now(),
        });
        state.redraw();
        InFlight {
            shared: Arc::clone(&self.shared),
            id,
        }
    }

    pub fn finished(&self, bytes: u64, worked_on: bool) {
        let mut state = self.shared.state();
        if worked_on {
            state.worked_bytes = state.worked_bytes.saturating_add(bytes);
        }
        let worked = state.worked_bytes;
        let elapsed = state.started.elapsed();
        let Some(overall) = &mut state.overall else {
            return;
        };
        overall.finished += 1;
        overall.done = overall.done.saturating_add(bytes);
        let left = overall.total.saturating_sub(overall.done);
        if worked > 0 {
            let at_this_pace = elapsed.mul_f64(left as f64 / worked as f64);
            overall.expected_end = Some(Instant::now() + at_this_pace);
        }
    }

    pub fn above<T>(&self, print: impl FnOnce() -> T) -> T {
        let state = self.shared.state();
        state.erase();
        let printed = print();
        state.redraw();
        printed
    }

    pub fn clear(&self) {
        {
            let mut state = self.shared.state();
            state.stopped = true;
            state.erase();
            state.drawn = false;
        }
        self.shared.stop.notify_all();
        let ticker = self
            .ticker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(ticker) = ticker {
            let _stopped_with_the_board = ticker.join();
        }
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        self.clear();
    }
}

impl InFlight {
    pub fn doing(&self, what: &str) {
        let mut state = self.shared.state();
        if let Some(flight) = state.flights.iter_mut().find(|flight| flight.id == self.id) {
            what.clone_into(&mut flight.doing);
        }
        state.redraw();
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut state = self.shared.state();
        state.flights.retain(|flight| flight.id != self.id);
        state.redraw();
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tick_until_stopped(&self) {
        let mut state = self.state();
        while !state.stopped {
            state = self
                .stop
                .wait_timeout(state, REDRAW_EVERY)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            if !state.stopped {
                state.redraw();
            }
        }
    }
}

impl State {
    fn redraw(&self) {
        if !self.drawn {
            return;
        }
        let (rows, columns) = terminal_size();
        let lines = self.lines(rows, columns, Instant::now());
        let mut frame = String::from(ERASE_FROM_THE_BOARD_DOWN);
        frame.push_str(&lines.join("\n"));
        if lines.len() > 1 {
            let _in_memory = write!(frame, "\x1b[{}A", lines.len() - 1);
        }
        frame.push('\r');
        write_to_the_terminal(&frame);
    }

    fn erase(&self) {
        if self.drawn {
            write_to_the_terminal(ERASE_FROM_THE_BOARD_DOWN);
        }
    }

    fn lines(&self, rows: usize, columns: usize, now: Instant) -> Vec<String> {
        let paint = Paint {
            coloured: self.coloured,
        };
        let symbols = &self.symbols;
        let room = rows.saturating_sub(SPARE_ROWS).max(1);
        let overall = self
            .overall
            .as_ref()
            .map(|overall| overall_line(overall, symbols, &paint, columns, now));
        let for_flights = room.saturating_sub(usize::from(overall.is_some()));
        let shown = if self.flights.len() <= for_flights {
            self.flights.len()
        } else {
            for_flights.saturating_sub(1)
        };
        let hidden = self.flights.len() - shown;
        let flights = self.flights[..shown].iter().map(|flight| {
            in_flight_line(
                &InFlightParts {
                    mark: symbols.working,
                    name: &flight.name,
                    doing: &flight.doing,
                    took: &seconds(now.saturating_duration_since(flight.started)),
                },
                &paint,
                columns,
            )
        });
        let more = (hidden > 0 && for_flights > 0).then(|| {
            let more = if shown == 0 {
                format!("{hidden} at work")
            } else {
                format!("and {hidden} more")
            };
            fitted(
                &format!(
                    "{} {}",
                    paint.with(ACCENT, symbols.working),
                    paint.with(QUIET, more)
                ),
                columns,
            )
        });
        flights.chain(more).chain(overall).collect()
    }
}

struct InFlightParts<'a> {
    mark: &'a str,
    name: &'a str,
    doing: &'a str,
    took: &'a str,
}

fn in_flight_line(parts: &InFlightParts, paint: &Paint, columns: usize) -> String {
    let mark = paint.with(ACCENT, parts.mark);
    let name = paint.with(STRONG, parts.name);
    let took = paint.with(QUIET, parts.took);
    let doing = paint.with(QUIET, parts.doing);
    let everything = format!("{mark} {name} {doing}  {took}");
    let without_what = format!("{mark} {name}  {took}");
    first_that_fits([everything, without_what], columns)
}

fn overall_line(
    overall: &Overall,
    symbols: &Symbols,
    paint: &Paint,
    columns: usize,
    now: Instant,
) -> String {
    let count = paint.with(
        STRONG,
        format!("{}/{} {}", overall.finished, overall.files, overall.noun),
    );
    let sizes = format!("{} of {}", bytes(overall.done), bytes(overall.total));
    let left = overall.expected_end.map(|end| {
        let left = end.saturating_duration_since(now);
        let left = if left.is_zero() {
            String::from("almost done")
        } else {
            format!("about {} left", long_time(left))
        };
        paint.with(QUIET, left)
    });
    let words = match &left {
        Some(left) => format!("{count}  {sizes}  {left}"),
        None => format!("{count}  {sizes}"),
    };
    let room = columns.saturating_sub(SPARE_COLUMNS);
    let bar = room
        .saturating_sub(visible_width(&words) + 1)
        .min(WIDEST_BAR);
    let with_a_bar = (bar >= NARROWEST_BAR).then(|| {
        format!(
            "{} {words}",
            bar_of(symbols, bar, overall.done, overall.total)
        )
    });
    let short = format!("{count}  {sizes}");
    first_that_fits(with_a_bar.into_iter().chain([words, short]), columns)
}

fn bar_of(symbols: &Symbols, width: usize, done: u64, total: u64) -> String {
    let mut cells = symbols.bar.chars();
    let full = cells.next().unwrap_or('#');
    let empty = cells.next_back().unwrap_or('.');
    let head = cells.next().unwrap_or(empty);
    let share = if total == 0 {
        1.0
    } else {
        done as f64 / total as f64
    };
    let filled = ((share * width as f64).floor() as usize).min(width);
    let heads = usize::from(filled < width);
    let empties = width - filled - heads;
    [(full, filled), (head, heads), (empty, empties)]
        .into_iter()
        .flat_map(|(cell, count)| std::iter::repeat_n(cell, count))
        .collect()
}

fn first_that_fits(choices: impl IntoIterator<Item = String>, columns: usize) -> String {
    let room = columns.saturating_sub(SPARE_COLUMNS);
    let mut last = String::new();
    for choice in choices {
        if visible_width(&choice) <= room {
            return choice;
        }
        last = choice;
    }
    fitted(&last, columns)
}

fn fitted(line: &str, columns: usize) -> String {
    let room = columns.saturating_sub(SPARE_COLUMNS);
    let mut kept = String::with_capacity(line.len());
    let mut shown = 0;
    let mut styled = false;
    let mut cut = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            kept.push(c);
            if chars.next_if_eq(&'[').is_some() {
                kept.push('[');
                for part in chars.by_ref() {
                    kept.push(part);
                    if ('\x40'..='\x7e').contains(&part) {
                        break;
                    }
                }
            }
            styled = true;
            continue;
        }
        if shown == room {
            cut = true;
            break;
        }
        kept.push(c);
        shown += 1;
    }
    if cut && styled {
        kept.push_str("\x1b[0m");
    }
    kept
}

pub fn fitted_lines(text: &str, columns: usize) -> String {
    text.split_inclusive('\n')
        .map(|line| match line.strip_suffix('\n') {
            Some(body) => fitted(body, columns) + "\n",
            None => fitted(line, columns),
        })
        .collect()
}

fn visible_width(line: &str) -> usize {
    let mut shown = 0;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.next() == Some('[') {
                for part in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&part) {
                        break;
                    }
                }
            }
            continue;
        }
        shown += 1;
    }
    shown
}

fn terminal_size() -> (usize, usize) {
    console::Term::stderr()
        .size_checked()
        .map_or(WHEN_THE_SIZE_IS_UNKNOWN, |(rows, columns)| {
            (usize::from(rows), usize::from(columns))
        })
}

fn write_to_the_terminal(frame: &str) {
    let mut terminal = anstream::AutoStream::always_ansi(io::stderr().lock());
    let _a_lost_frame_is_redrawn_on_the_next_tick = terminal
        .write_all(frame.as_bytes())
        .and_then(|()| terminal.flush());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::look::{ASCII, UNICODE};

    const WIDTHS: [usize; 9] = [0, 1, 2, 10, 20, 40, 60, 80, 200];

    #[test]
    fn a_line_is_cut_to_one_column_less_than_the_terminal() {
        assert_eq!(fitted("abcdef", 4), "abc");
        assert_eq!(fitted("abc", 4), "abc");
        assert_eq!(fitted("abcd", 4), "abc");
        assert_eq!(fitted("abc", 1), "");
        assert_eq!(fitted("abc", 0), "");
        assert_eq!(fitted("» name ✓", 7), "» name");
    }

    #[test]
    fn each_printed_line_is_cut_on_its_own_and_keeps_its_line_end() {
        assert_eq!(fitted_lines("abcdef\nab\n\nabcdef", 5), "abcd\nab\n\nabcd");
        assert_eq!(fitted_lines("", 5), "");
    }

    #[test]
    fn colour_codes_take_no_columns_and_a_cut_line_ends_its_colour() {
        let red = "\x1b[31mabcdef\x1b[0m";
        assert_eq!(visible_width(red), 6);
        assert_eq!(fitted(red, 4), "\x1b[31mabc\x1b[0m");
        assert_eq!(fitted(red, 10), red);
    }

    #[test]
    fn every_board_line_fits_at_any_width() {
        let start = Instant::now();
        for symbols in [UNICODE, ASCII] {
            for coloured in [false, true] {
                let state = State {
                    drawn: true,
                    stopped: false,
                    flights: (0..5)
                        .map(|id| Flight {
                            id,
                            name: format!("{id}2513115{id}.dem   "),
                            doing: String::from("packing and checking"),
                            started: start,
                        })
                        .collect(),
                    next_id: 5,
                    overall: Some(Overall {
                        files: 12,
                        finished: 3,
                        total: 2_400_000_000,
                        done: 800_000_000,
                        expected_end: Some(start + Duration::from_secs(400)),
                        noun: "files",
                    }),
                    worked_bytes: 800_000_000,
                    started: start,
                    symbols,
                    coloured,
                };
                for columns in WIDTHS {
                    for line in state.lines(40, columns, start + Duration::from_secs(61)) {
                        assert!(visible_width(&line) < columns.max(1), "{columns}: {line:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn wide_lines_keep_everything_and_narrow_ones_drop_the_least_useful_part_first() {
        let start = Instant::now();
        let paint = Paint { coloured: false };
        let parts = InFlightParts {
            mark: "»",
            name: "a.dem",
            doing: "packing",
            took: "12 s",
        };
        assert_eq!(in_flight_line(&parts, &paint, 80), "» a.dem packing  12 s");
        assert_eq!(in_flight_line(&parts, &paint, 20), "» a.dem  12 s");
        assert_eq!(in_flight_line(&parts, &paint, 6), "» a.d");
        let overall = Overall {
            files: 4,
            finished: 1,
            total: 400,
            done: 100,
            expected_end: None,
            noun: "files",
        };
        assert_eq!(
            overall_line(&overall, &UNICODE, &paint, 41, start),
            "███▌░░░░░░░░░░ 1/4 files  100 B of 400 B"
        );
        assert_eq!(
            overall_line(&overall, &UNICODE, &paint, 30, start),
            "1/4 files  100 B of 400 B"
        );
    }

    #[test]
    fn a_short_terminal_shows_fewer_files_and_how_many_more() {
        let start = Instant::now();
        let state = State {
            drawn: true,
            stopped: false,
            flights: (0..5)
                .map(|id| Flight {
                    id,
                    name: format!("{id}.dem"),
                    doing: String::new(),
                    started: start,
                })
                .collect(),
            next_id: 5,
            overall: Some(Overall {
                files: 9,
                finished: 0,
                total: 9,
                done: 0,
                expected_end: None,
                noun: "files",
            }),
            worked_bytes: 0,
            started: start,
            symbols: ASCII,
            coloured: false,
        };
        let rows_of = |rows| state.lines(rows, 80, start);
        assert_eq!(rows_of(40).len(), 6);
        assert_eq!(rows_of(7).len(), 6);
        let four = rows_of(5);
        assert_eq!(four.len(), 4);
        assert_eq!(four[2], "> and 3 more");
        assert_eq!(rows_of(3)[0], "> 5 at work");
        assert_eq!(rows_of(2).len(), 1);
        assert_eq!(rows_of(1).len(), 1);
    }
}
