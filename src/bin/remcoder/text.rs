use std::time::Duration;

use anstyle::Style;
use remcoder::archive::{Info, Report, column_name, hex};
use remcoder::backend::ColumnSize;
use remcoder::columns::Layer;
use remcoder::format::KnownCodec;
use remcoder::snappy;

use crate::look::{
    ACCENT, BAD, GOOD, QUIET, REMOVED, STRONG, Symbols, WARN, bytes, gauge, how_much_smaller,
    long_time, padded, paint, seconds,
};

const LAYERS_SUMMED_IN_DETAILS: [Layer; 2] = [Layer::Message, Layer::Entity];
const LABEL_WIDTH: usize = 9;
const RATIO_WIDTH: usize = 12;
const SIZE_WIDTH: usize = 7;
const TIME_WIDTH: usize = 5;

pub struct Look {
    pub symbols: Symbols,
    pub details: bool,
    pub name_width: usize,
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
    fn headline(&self, symbol: &str, style: Style, name: &str) -> String {
        format!(
            "{} {}",
            paint(style, symbol),
            paint(STRONG, padded(name, self.name_width))
        )
    }

    fn sizes(&self, before: u64, after: u64) -> String {
        self.sizes_in(before, after, SIZE_WIDTH)
    }

    fn sizes_in(&self, before: u64, after: u64, width: usize) -> String {
        format!(
            "{} {} {}",
            paint(QUIET, format!("{:>width$}", bytes(before))),
            paint(QUIET, self.symbols.arrow),
            paint(STRONG, format!("{:>width$}", bytes(after)))
        )
    }

    fn saving(&self, before: u64, after: u64) -> String {
        format!(
            "{}  {}",
            gauge(&self.symbols, before, after),
            paint(
                GOOD,
                padded(&how_much_smaller(&self.symbols, before, after), RATIO_WIDTH)
            )
        )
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
        let mut text = format!(
            "{}  {}  {}  {}  {state}\n",
            self.headline(self.symbols.done, GOOD, name),
            self.sizes(report.original, report.archive),
            self.saving(report.original, report.archive),
            paint(QUIET, format!("{:>TIME_WIDTH$}", seconds(took))),
        );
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
        let mut text = format!(
            "{}  {}  {}  {}\n",
            self.headline(self.symbols.done, GOOD, name),
            self.sizes(archive, file),
            paint(QUIET, format!("{:>TIME_WIDTH$}", seconds(took))),
            paint(GOOD, "exact"),
        );
        if self.details {
            text.push_str(&self.paths(paths));
            text.push_str(&self.fact("sha256", sha256));
        }
        text
    }

    pub fn verified(&self, name: &str, file: u64, sha256: &str, took: Duration) -> String {
        let mut text = format!(
            "{}  {} {}  {}\n",
            self.headline(self.symbols.done, GOOD, name),
            paint(GOOD, "restores exactly to"),
            paint(STRONG, bytes(file)),
            paint(QUIET, seconds(took)),
        );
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
        let mut text = format!(
            "{}  {}  {}\n",
            self.headline(symbol, style, name),
            self.sizes(info.original, info.archive),
            self.saving(info.original, info.archive),
        );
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
        let mut text = format!(
            "\n{}  {}\n",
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
        let elapsed = paint(QUIET, format!("in {}", long_time(took)));
        let finish = match words.finish {
            Finish::Packed if tally.restored > 0 => Finish::Restored,
            finish => finish,
        };
        let totals = match finish {
            Finish::Packed if read > 0 => Some(format!(
                "{}  {}  {}",
                self.sizes_in(read, written, 0),
                self.saving(read, written),
                elapsed
            )),
            Finish::Restored if read > 0 => {
                Some(format!("{}  {elapsed}", self.sizes_in(read, written, 0)))
            }
            Finish::Checked if read > 0 => Some(format!(
                "{} {}  {elapsed}",
                paint(STRONG, bytes(read)),
                paint(QUIET, "of archives checked")
            )),
            _ => None,
        };
        if let Some(totals) = totals {
            text.push_str(&format!("  {totals}\n"));
        }
        if let Some(flourish) = flourish(tally, finish) {
            text.push_str(&format!("  {}\n", paint(ACCENT, flourish)));
        }
        text
    }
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
