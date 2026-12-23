use std::fmt::Write;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressState, ProgressStyle};

use crate::look::{ACCENT, QUIET, STRONG, Symbols, bytes, long_time, paint, seconds};

const REDRAW_EVERY: Duration = Duration::from_millis(250);
const WIDEST_BAR: usize = 24;
const NARROWEST_BAR: usize = 6;
const OVERALL_BESIDES_THE_BAR: usize = 58;
const OVERALL_WITHOUT_A_BAR: &str = "{prefix}  {sizes}  {left}";
const IN_FLIGHT: &str = "{prefix} {msg}  {took}";

pub struct Board {
    multi: MultiProgress,
    overall: Option<ProgressBar>,
    files: usize,
    finished: AtomicUsize,
    worked_bytes: AtomicU64,
    started: Instant,
    expected_end: ExpectedEnd,
    noun: &'static str,
    symbols: Symbols,
    coloured: bool,
}

pub struct InFlight {
    bar: ProgressBar,
    multi: MultiProgress,
    coloured: bool,
}

#[derive(Clone, Default)]
struct ExpectedEnd(Arc<Mutex<Option<Instant>>>);

impl ExpectedEnd {
    fn set(&self, at: Instant) {
        if let Ok(mut expected) = self.0.lock() {
            *expected = Some(at);
        }
    }

    fn left(&self) -> Option<Duration> {
        let expected = self.0.lock().ok().and_then(|expected| *expected)?;
        Some(expected.saturating_duration_since(Instant::now()))
    }
}

impl Board {
    pub fn new(
        drawn: bool,
        columns: Option<usize>,
        files: usize,
        total_bytes: u64,
        noun: &'static str,
        symbols: Symbols,
        coloured: bool,
    ) -> Board {
        let target = if drawn {
            ProgressDrawTarget::stderr()
        } else {
            ProgressDrawTarget::hidden()
        };
        let multi = MultiProgress::with_draw_target(target);
        let expected_end = ExpectedEnd::default();
        let overall = (files > 1).then(|| {
            let bar = multi.add(ProgressBar::new(total_bytes));
            bar.set_style(overall_style(
                &expected_end,
                &overall_template(columns),
                symbols,
                coloured,
            ));
            bar.enable_steady_tick(REDRAW_EVERY);
            bar
        });
        let board = Board {
            multi,
            overall,
            files,
            finished: AtomicUsize::new(0),
            worked_bytes: AtomicU64::new(0),
            started: Instant::now(),
            expected_end,
            noun,
            symbols,
            coloured,
        };
        board.show_count(0);
        board
    }

    pub fn start(&self, name: &str) -> InFlight {
        let spinner = ProgressBar::new_spinner();
        let bar = match &self.overall {
            Some(overall) => self.multi.insert_before(overall, spinner),
            None => self.multi.add(spinner),
        };
        if let Ok(style) = ProgressStyle::with_template(IN_FLIGHT) {
            let coloured = self.coloured;
            bar.set_style(style.with_key(
                "took",
                move |state: &ProgressState, out: &mut dyn Write| {
                    let took = paint(QUIET, seconds(state.elapsed()));
                    let _drawn_on_the_next_tick = out.write_str(&shown(&took, coloured));
                },
            ));
        }
        let prefix = format!(
            "{} {}",
            paint(ACCENT, self.symbols.working),
            paint(STRONG, name)
        );
        bar.set_prefix(shown(&prefix, self.coloured));
        bar.enable_steady_tick(REDRAW_EVERY);
        InFlight {
            bar,
            multi: self.multi.clone(),
            coloured: self.coloured,
        }
    }

    pub fn finished(&self, bytes: u64, worked_on: bool) {
        let finished = self.finished.fetch_add(1, Ordering::Relaxed) + 1;
        let Some(overall) = &self.overall else {
            return;
        };
        overall.inc(bytes);
        if worked_on {
            self.worked_bytes.fetch_add(bytes, Ordering::Relaxed);
        }
        let worked = self.worked_bytes.load(Ordering::Relaxed);
        let left = overall
            .length()
            .unwrap_or(0)
            .saturating_sub(overall.position());
        if worked > 0 {
            let at_this_pace = self.started.elapsed().mul_f64(left as f64 / worked as f64);
            self.expected_end.set(Instant::now() + at_this_pace);
        }
        self.show_count(finished);
    }

    fn show_count(&self, finished: usize) {
        if let Some(overall) = &self.overall {
            let count = format!("{finished}/{} {}", self.files, self.noun);
            overall.set_prefix(shown(&paint(STRONG, count), self.coloured));
        }
    }

    pub fn above<T>(&self, print: impl FnOnce() -> T) -> T {
        self.multi.suspend(print)
    }

    pub fn clear(&self) {
        if let Some(overall) = &self.overall {
            overall.finish_and_clear();
        }
        let _nothing_left_to_draw = self.multi.clear();
    }
}

impl InFlight {
    pub fn doing(&self, what: &str) {
        self.bar
            .set_message(shown(&paint(QUIET, what), self.coloured));
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.bar.finish_and_clear();
        self.multi.remove(&self.bar);
    }
}

fn overall_template(columns: Option<usize>) -> String {
    let bar = columns.map_or(WIDEST_BAR, |columns| {
        columns
            .saturating_sub(OVERALL_BESIDES_THE_BAR)
            .min(WIDEST_BAR)
    });
    if bar < NARROWEST_BAR {
        OVERALL_WITHOUT_A_BAR.to_owned()
    } else {
        format!("{{bar:{bar}}} {OVERALL_WITHOUT_A_BAR}")
    }
}

fn overall_style(
    expected_end: &ExpectedEnd,
    template: &str,
    symbols: Symbols,
    coloured: bool,
) -> ProgressStyle {
    let Ok(style) = ProgressStyle::with_template(template) else {
        return ProgressStyle::default_bar();
    };
    let expected_end = expected_end.clone();
    style
        .progress_chars(symbols.bar)
        .with_key("sizes", |state: &ProgressState, out: &mut dyn Write| {
            let total = state.len().unwrap_or(0);
            let _drawn_on_the_next_tick = write!(out, "{} of {}", bytes(state.pos()), bytes(total));
        })
        .with_key("left", move |_: &ProgressState, out: &mut dyn Write| {
            let Some(left) = expected_end.left() else {
                return;
            };
            let left = if left.is_zero() {
                String::from("almost done")
            } else {
                format!("about {} left", long_time(left))
            };
            let _drawn_on_the_next_tick = out.write_str(&shown(&paint(QUIET, left), coloured));
        })
}

fn shown(styled: &str, coloured: bool) -> String {
    if coloured {
        styled.to_owned()
    } else {
        anstream::adapter::strip_str(styled).to_string()
    }
}
