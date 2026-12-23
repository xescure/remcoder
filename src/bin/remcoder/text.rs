use std::time::Duration;

use anstyle::Style;
use remcoder::archive::{Info, Report, column_name, hex};
use remcoder::backend::ColumnSize;
use remcoder::columns::Layer;
use remcoder::format::KnownCodec;
use remcoder::snappy;

use crate::look::{
    ACCENT, BAD, GAUGE_CELLS, GOOD, QUIET, REMOVED, STRONG, Symbols, WARN, bytes, gauge,
    how_much_smaller, long_time, padded, paint, seconds, short_time, shortened, times_smaller,
};

const LAYERS_SUMMED_IN_DETAILS: [Layer; 2] = [Layer::Message, Layer::Entity];
const LABEL_WIDTH: usize = 9;
const RATIO_WIDTH: usize = 12;
const SHORT_RATIO_WIDTH: usize = 5;
const SIZE_WIDTH: usize = 7;
const TIME_WIDTH: usize = 6;
const STATE_WIDTH: usize = 5;
const GAP: usize = 2;
const SYMBOL_AND_SPACE: usize = 2;
const LONGEST_NAME_ALIGNED: usize = 40;
const SHORTEST_NAME_BESIDE_THE_GAUGE: usize = 24;
const SHORTEST_NAME: usize = 16;
const TINIEST_NAME: usize = 8;
const TOTAL: &str = "total";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Room {
    Everything,
    NoGauge,
    ShortRatio,
    NoTime,
}

impl Room {
    const fn shows_gauge(self) -> bool {
        matches!(self, Room::Everything)
    }

    const fn shows_ratio_in_words(self) -> bool {
        matches!(self, Room::Everything | Room::NoGauge)
    }

    const fn shows_time(self) -> bool {
        !matches!(self, Room::NoTime)
    }

    const fn shortest_name(self) -> usize {
        if self.shows_gauge() {
            SHORTEST_NAME_BESIDE_THE_GAUGE
        } else {
            SHORTEST_NAME
        }
    }

    const fn besides_the_name(self) -> usize {
        let sizes = 2 * SIZE_WIDTH + 3;
        let always = SYMBOL_AND_SPACE + GAP + sizes + GAP + STATE_WIDTH;
        let gauge = if self.shows_gauge() {
            GAP + GAUGE_CELLS
        } else {
            0
        };
        let ratio = if self.shows_ratio_in_words() {
            GAP + RATIO_WIDTH
        } else {
            GAP + SHORT_RATIO_WIDTH
        };
        let time = if self.shows_time() {
            GAP + TIME_WIDTH
        } else {
            0
        };
        always + gauge + ratio + time
    }
}

pub fn fit(longest_name: usize, columns: Option<usize>) -> (Room, usize) {
    let wanted = longest_name.clamp(TOTAL.len(), LONGEST_NAME_ALIGNED);
    let Some(columns) = columns else {
        return (Room::Everything, wanted);
    };
    [
        Room::Everything,
        Room::NoGauge,
        Room::ShortRatio,
        Room::NoTime,
    ]
    .into_iter()
    .find_map(|room| {
        let room_for_the_name = columns.saturating_sub(room.besides_the_name());
        (room_for_the_name >= wanted.min(room.shortest_name()))
            .then(|| (room, wanted.min(room_for_the_name)))
    })
    .unwrap_or_else(|| {
        let left = columns.saturating_sub(Room::NoTime.besides_the_name());
        (Room::NoTime, wanted.min(left.max(TINIEST_NAME)))
    })
}

pub struct Look {
    pub symbols: Symbols,
    pub details: bool,
    pub name_width: usize,
    pub room: Room,
    pub names_shortened: bool,
}

pub struct Paths {
    pub input: String,
    pub output: String,
}

pub struct Words {
    pub one: &'static str,
    pub noun: &'static str,
    pub done: &'static str,
    pub skipped: &'static str,
    pub finish: Finish,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    Packed,
    Restored,
    Checked,
    Read,
}

#[derive(Default)]
pub struct Tally {
    pub done: u64,
    pub skipped: u64,
    pub failed: u64,
    pub read: u64,
    pub written: u64,
    pub removed: u64,
    pub restored: u64,
}

fn percent(n: u64, of: u64) -> f64 {
    if of == 0 {
        0.0
    } else {
        100.0 * n as f64 / of as f64
    }
}

impl Look {
    pub fn new(
        symbols: Symbols,
        details: bool,
        longest_name: usize,
        columns: Option<usize>,
    ) -> Look {
        let (room, name_width) = fit(longest_name, columns);
        Look {
            symbols,
            details,
            name_width,
            room,
            names_shortened: columns.is_some(),
        }
    }

    pub fn name(&self, name: &str) -> String {
        if self.names_shortened {
            shortened(&self.symbols, name, self.name_width)
        } else {
            name.to_owned()
        }
    }

    fn headline(&self, symbol: &str, style: Style, name: &str) -> String {
        format!(
            "{} {}",
            paint(style, symbol),
            paint(STRONG, padded(&self.name(name), self.name_width))
        )
    }

    fn total(&self) -> String {
        format!(
            "{}{}",
            " ".repeat(SYMBOL_AND_SPACE),
            paint(QUIET, padded(TOTAL, self.name_width))
        )
    }

    fn time(&self, took: Duration) -> Option<String> {
        self.room
            .shows_time()
            .then(|| paint(QUIET, format!("{:>TIME_WIDTH$}", short_time(took))))
    }

    fn sizes(&self, before: u64, after: u64) -> String {
        format!(
            "{} {} {}",
            paint(QUIET, format!("{:>SIZE_WIDTH$}", bytes(before))),
            paint(QUIET, self.symbols.arrow),
            paint(STRONG, format!("{:>SIZE_WIDTH$}", bytes(after)))
        )
    }

    fn saving(&self, before: u64, after: u64) -> Vec<String> {
        let (ratio, width) = if self.room.shows_ratio_in_words() {
            (how_much_smaller(&self.symbols, before, after), RATIO_WIDTH)
        } else {
            (
                times_smaller(&self.symbols, before, after),
                SHORT_RATIO_WIDTH,
            )
        };
        let padding = " ".repeat(width.saturating_sub(ratio.chars().count()));
        let gauge = self
            .room
            .shows_gauge()
            .then(|| gauge(&self.symbols, before, after));
        gauge
            .into_iter()
            .chain([format!("{}{padding}", paint(GOOD, ratio))])
            .collect()
    }

    fn note(&self, symbol: &str, style: Style, text: impl AsRef<str>) -> String {
        format!(
            "  {} {}\n",
            paint(style, symbol),
            paint(style, text.as_ref())
        )
    }

    fn fact(&self, label: &str, text: impl AsRef<str>) -> String {
        format!(
            "  {} {}\n",
            paint(QUIET, padded(label, LABEL_WIDTH)),
            text.as_ref()
        )
    }

    fn paths(&self, paths: &Paths) -> String {
        self.fact(
            "file",
            format!("{} {} {}", paths.input, self.symbols.arrow, paths.output),
        )
    }

    pub fn packed(&self, name: &str, report: &Report, paths: &Paths) -> String {
        let took = report.pack_time + report.verify_time;
        let state = if report.verified {
            paint(GOOD, "exact")
        } else {
            paint(WARN, format!("{} unchecked", self.symbols.warning))
        };
        let mut text = row([
            self.headline(self.symbols.done, GOOD, name),
            self.sizes(report.original, report.archive),
        ]
        .into_iter()
        .chain(self.saving(report.original, report.archive))
        .chain(self.time(took))
        .chain([state]));
        if report.level != report.requested {
            text.push_str(&self.note(
                self.symbols.warning,
                WARN,
                format!(
                    "packed at the {} level, not {}: a bigger archive than it could be",
                    report.level.name(),
                    report.requested.name()
                ),
            ));
        }
        if !report.verified {
            text.push_str(&self.note(
                self.symbols.warning,
                WARN,
                "not checked: run remcoder verify on it before you trust it",
            ));
        }
        if self.details {
            text.push_str(&self.pack_details(report, paths));
        }
        text
    }

    fn pack_details(&self, report: &Report, paths: &Paths) -> String {
        let mut text = self.paths(paths);
        text.push_str(&self.fact("sha256", hex(&report.sha256)));
        let check = if report.verified {
            format!(", check {}", seconds(report.verify_time))
        } else {
            String::new()
        };
        text.push_str(&self.fact(
            "packed",
            format!(
                "{} profile, {} level, pack {}{check}",
                report.profile.name(),
                report.level.name(),
                seconds(report.pack_time)
            ),
        ));
        for step in &report.stepped_down {
            text.push_str(&self.fact("not", format!("{}: {}", step.level.name(), step.reason)));
        }
        let counts = &report.counts;
        text.push_str(&self.fact(
            "frames",
            format!(
                "{}, of which snappy {}: recompressed exactly {}, rebuilt from side information {}, kept raw {}",
                counts.frames,
                counts.snappy_frames,
                counts.snappy_recompressed,
                counts.snappy_side_info,
                counts.snappy_kept_raw
            ),
        ));
        text.push_str(&self.fact("codecs", codec_names(&report.codecs)));
        if report.tail() > 0 {
            text.push_str(&self.not_understood(format!(
                "{} ({:.2}% of the file) are not complete frames and are stored as opaque tail",
                bytes(report.tail()),
                percent(report.tail(), report.original)
            )));
        }
        if counts.snappy_kept_raw > 0 {
            text.push_str(&self.not_understood(format!(
                "{} snappy frames ({}) could not be taken apart and are stored compressed",
                counts.snappy_kept_raw,
                bytes(report.column(snappy::column::KEPT_RAW).0)
            )));
        }
        if counts.codec_fallbacks > 0 {
            text.push_str(&self.not_understood(format!(
                "{} frame bodies were refused by the {} codec and are stored raw; the first: {}",
                counts.codec_fallbacks,
                report.level.name(),
                counts
                    .first_fallback
                    .as_deref()
                    .unwrap_or("no reason given")
            )));
        }
        text.push('\n');
        text.push_str(&self.part_table(report));
        text
    }

    fn not_understood(&self, what: String) -> String {
        self.note(
            self.symbols.warning,
            WARN,
            format!("not understood: {what}"),
        )
    }

    fn part_table(&self, report: &Report) -> String {
        let row = |name: &str, raw: Option<u64>, coded: u64| {
            format!(
                "  {:<30}{:>10}{:>10}{:>8.1}%\n",
                name,
                raw.map_or("-".to_owned(), bytes),
                bytes(coded),
                percent(coded, report.archive)
            )
        };
        let mut text = paint(
            QUIET,
            format!(
                "  {:<30}{:>10}{:>10}{:>9}\n",
                "part", "raw", "coded", "share"
            ),
        );
        for column in &report.columns {
            if !LAYERS_SUMMED_IN_DETAILS.contains(&column.key.layer) {
                text.push_str(&row(
                    &report.column_name(column.key),
                    Some(column.raw),
                    column.coded,
                ));
            }
        }
        for layer in LAYERS_SUMMED_IN_DETAILS {
            let count = report
                .columns
                .iter()
                .filter(|c| c.key.layer == layer)
                .count();
            if count > 0 {
                let (raw, coded) = report.layer(layer);
                text.push_str(&row(
                    &format!("{} layer ({count} columns)", layer.name()),
                    Some(raw),
                    coded,
                ));
            }
        }
        text.push_str(&row("archive header", None, report.overhead()));
        let (raw, coded) = report.snappy_side();
        text.push_str(&row("snappy side info (sum)", Some(raw), coded));
        text
    }

    pub fn restored(
        &self,
        name: &str,
        archive: u64,
        file: u64,
        sha256: &str,
        took: Duration,
        paths: &Paths,
    ) -> String {
        let mut text = row([
            self.headline(self.symbols.done, GOOD, name),
            self.sizes(archive, file),
        ]
        .into_iter()
        .chain(self.time(took))
        .chain([paint(GOOD, "exact")]));
        if self.details {
            text.push_str(&self.paths(paths));
            text.push_str(&self.fact("sha256", sha256));
        }
        text
    }

    pub fn verified(&self, name: &str, file: u64, sha256: &str, took: Duration) -> String {
        let mut text = row([
            self.headline(self.symbols.done, GOOD, name),
            format!(
                "{} {}",
                paint(GOOD, "restores exactly to"),
                paint(STRONG, format!("{:>SIZE_WIDTH$}", bytes(file)))
            ),
        ]
        .into_iter()
        .chain(self.time(took)));
        if self.details {
            text.push_str(&self.fact("sha256", sha256));
        }
        text
    }

    pub fn described(&self, name: &str, info: &Info) -> String {
        let (symbol, style) = if info.verified {
            (self.symbols.done, GOOD)
        } else {
            (self.symbols.warning, WARN)
        };
        let mut text = row([
            self.headline(symbol, style, name),
            self.sizes(info.original, info.archive),
        ]
        .into_iter()
        .chain(self.saving(info.original, info.archive)));
        let checked = if info.verified {
            paint(GOOD, "yes, restored and compared when it was packed")
        } else {
            paint(
                WARN,
                "no: packed with --no-verify; run remcoder verify before you trust it",
            )
        };
        text.push_str(&self.fact("checked", checked));
        text.push_str(&self.fact(
            "packed",
            format!(
                "{} profile, {} level",
                info.profile.name(),
                info.level.name()
            ),
        ));
        text.push_str(&self.fact("sha256", hex(&info.sha256)));
        text.push_str(&self.fact(
            "format",
            format!(
                "experimental, container version {}, written by remcoder {}",
                info.container_version, info.written_by
            ),
        ));
        text.push_str(&self.fact("codecs", codec_names(&info.codecs)));
        if self.details {
            text.push_str(&self.codec_table(&info.codecs));
            text.push_str(&column_table(&info.columns));
            if info.columns.iter().any(|c| c.key.layer == Layer::Entity) {
                text.push_str(&paint(
                    QUIET,
                    "\n  Entity columns are named by number here: their names come from walking\n  the replay, which pack does and info does not.\n",
                ));
            }
        }
        text
    }

    fn codec_table(&self, codecs: &[KnownCodec]) -> String {
        codecs
            .iter()
            .map(|known| self.fact("", format!("{}, {}", known.codec, known.name)))
            .collect()
    }

    pub fn skipped(&self, name: &str, what: &str, output: &str) -> String {
        format!(
            "{}  {}\n",
            self.headline(self.symbols.skipped, QUIET, name),
            paint(QUIET, format!("{what}: {output} exists"))
        )
    }

    pub fn failed(
        &self,
        name: &str,
        error: &str,
        cause: Option<&str>,
        tip: Option<&str>,
    ) -> String {
        let mut text = format!(
            "{}  {} {error}\n",
            self.headline(self.symbols.failed, BAD, name),
            paint(BAD, "error:")
        );
        if let Some(cause) = cause.filter(|_| self.details) {
            text.push_str(&self.fact("cause", paint(QUIET, cause)));
        }
        if let Some(tip) = tip {
            text.push_str(&tip_line(tip));
        }
        text
    }

    pub fn removed(&self, path: &str) -> String {
        format!(
            "  {} {}\n",
            paint(REMOVED, self.symbols.removed),
            paint(REMOVED, format!("removed {path}"))
        )
    }

    pub fn summary(&self, tally: &Tally, files: usize, words: &Words, took: Duration) -> String {
        let symbols = &self.symbols;
        let counts = [
            (tally.done, symbols.done, GOOD, words.done),
            (tally.skipped, symbols.skipped, QUIET, words.skipped),
            (tally.failed, symbols.failed, BAD, "failed"),
            (tally.removed, symbols.removed, REMOVED, "removed"),
        ];
        let counted: Vec<String> = counts
            .iter()
            .filter(|(count, ..)| *count > 0)
            .map(|(count, symbol, style, word)| {
                format!(
                    "{} {}",
                    paint(*style, symbol),
                    paint(*style, format!("{count} {word}"))
                )
            })
            .collect();
        let rows_above = tally.done + tally.failed + if self.details { tally.skipped } else { 0 };
        let mut text = format!(
            "{}{}  {}\n",
            if rows_above > 0 { "\n" } else { "" },
            paint(
                STRONG,
                format!(
                    "{files} {}",
                    if files == 1 { words.one } else { words.noun }
                )
            ),
            counted.join("  ")
        );
        let (read, written) = (tally.read, tally.written);
        let elapsed = paint(QUIET, long_time(took));
        let finish = match words.finish {
            Finish::Packed if tally.restored > 0 => Finish::Restored,
            finish => finish,
        };
        let totals: Option<Vec<String>> = match finish {
            Finish::Packed if read > 0 => Some(
                [self.sizes(read, written)]
                    .into_iter()
                    .chain(self.saving(read, written))
                    .collect(),
            ),
            Finish::Restored if read > 0 => Some(vec![self.sizes(read, written)]),
            Finish::Checked if read > 0 => Some(vec![format!(
                "{} {}",
                paint(STRONG, format!("{:>SIZE_WIDTH$}", bytes(read))),
                paint(QUIET, "of archives checked")
            )]),
            _ => None,
        };
        if let Some(totals) = totals {
            text.push_str(&row([self.total()]
                .into_iter()
                .chain(totals)
                .chain([elapsed])));
        }
        if let Some(flourish) = flourish(tally, finish) {
            text.push_str(&format!("  {}\n", paint(ACCENT, flourish)));
        }
        text
    }
}

fn row(parts: impl IntoIterator<Item = String>) -> String {
    let line = parts.into_iter().collect::<Vec<_>>().join("  ");
    format!("{}\n", line.trim_end())
}

fn flourish(tally: &Tally, finish: Finish) -> Option<&'static str> {
    let nothing_failed = tally.failed == 0;
    match finish {
        Finish::Packed if nothing_failed && tally.done == 0 && tally.skipped > 0 => {
            Some("Nothing new to pack. Rem goes back to sleep.")
        }
        Finish::Packed if nothing_failed && tally.done > 0 => {
            Some("All tucked in. Rem can nap now.")
        }
        Finish::Checked if nothing_failed && tally.done > 0 => {
            Some("Every one gives its replay back, bit for bit.")
        }
        _ => None,
    }
}

pub fn tip_line(tip: &str) -> String {
    format!("  {} {}\n", paint(GOOD, "tip:"), tip)
}

fn codec_names(codecs: &[KnownCodec]) -> String {
    codecs
        .iter()
        .map(|known| known.name)
        .collect::<Vec<_>>()
        .join(", ")
}

fn column_table(columns: &[ColumnSize]) -> String {
    let mut text = paint(
        QUIET,
        format!(
            "\n  {:<30}{:>9}{:>10}{:>10}\n",
            "column", "coding", "raw", "coded"
        ),
    );
    for column in columns {
        text.push_str(&format!(
            "  {:<30}{:>9}{:>10}{:>10}\n",
            column_name(column.key),
            column.coding.name(),
            bytes(column.raw),
            bytes(column.coded)
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gauge_goes_first_then_the_name_shortens_then_words_and_time() {
        assert_eq!(fit(13, None), (Room::Everything, 13));
        assert_eq!(fit(60, None), (Room::Everything, LONGEST_NAME_ALIGNED));
        assert_eq!(fit(3, Some(100)), (Room::Everything, TOTAL.len()));
        assert_eq!(fit(13, Some(80)), (Room::Everything, 13));
        assert_eq!(fit(13, Some(70)), (Room::NoGauge, 13));
        assert_eq!(fit(60, Some(80)), (Room::NoGauge, 30));
        assert_eq!(fit(60, Some(100)), (Room::Everything, 38));
        assert_eq!(fit(40, Some(85)), (Room::NoGauge, 35));
        assert_eq!(fit(13, Some(56)), (Room::ShortRatio, 13));
        assert_eq!(fit(13, Some(48)), (Room::NoTime, 13));
        assert_eq!(fit(13, Some(30)), (Room::NoTime, TINIEST_NAME));
    }

    #[test]
    fn every_line_that_fits_stays_within_the_terminal() {
        for columns in 40..200 {
            for longest_name in [1, 13, 24, 60] {
                let (room, name) = fit(longest_name, Some(columns));
                if name > TINIEST_NAME {
                    assert!(
                        room.besides_the_name() + name <= columns,
                        "{columns} {longest_name}"
                    );
                }
            }
        }
    }
}
