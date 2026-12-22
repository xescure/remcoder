use std::fmt;

use remcoder::archive::{Info, Report, column_name, hex};
use remcoder::columns::Layer;
use remcoder::format::KnownCodec;
use remcoder::snappy;

fn percent(n: u64, of: u64) -> f64 {
    if of == 0 {
        0.0
    } else {
        100.0 * n as f64 / of as f64
    }
}

const LAYERS_SUMMED_IN_TEXT_REPORT: [Layer; 2] = [Layer::Message, Layer::Entity];

pub struct PackReport<'a>(pub &'a Report);

impl fmt::Display for PackReport<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let PackReport(report) = self;
        writeln!(
            f,
            "original  {:>12} bytes  sha256 {}",
            report.original,
            hex(&report.sha256)
        )?;
        writeln!(
            f,
            "archive   {:>12} bytes  {:.2}% of original",
            report.archive,
            percent(report.archive, report.original)
        )?;
        writeln!(f, "level     {}", report.level.name())?;
        writeln!(f, "profile   {}", report.profile.name())?;
        for step in &report.stepped_down {
            writeln!(f, "          not {}: {}", step.level.name(), step.reason)?;
        }
        writeln!(f)?;
        writeln!(
            f,
            "{:<26}{:>13}{:>13}{:>14}",
            "column", "raw bytes", "coded bytes", "% of archive"
        )?;
        let mut line = |name: &str, raw: Option<u64>, coded: u64| {
            let raw = raw.map_or("-".to_string(), |r| r.to_string());
            writeln!(
                f,
                "{name:<26}{raw:>13}{coded:>13}{:>14.3}",
                percent(coded, report.archive)
            )
        };
        for column in &report.columns {
            if !LAYERS_SUMMED_IN_TEXT_REPORT.contains(&column.key.layer) {
                line(
                    &report.column_name(column.key),
                    Some(column.raw),
                    column.coded,
                )?;
            }
        }
        for layer in LAYERS_SUMMED_IN_TEXT_REPORT {
            let count = report
                .columns
                .iter()
                .filter(|c| c.key.layer == layer)
                .count();
            if count > 0 {
                let (raw, coded) = report.layer(layer);
                line(
                    &format!("{} layer ({count} columns)", layer.name()),
                    Some(raw),
                    coded,
                )?;
            }
        }
        line("archive header", None, report.overhead())?;
        let (raw, coded) = report.snappy_side();
        line("snappy side info (sum)", Some(raw), coded)?;
        writeln!(f)?;
        let counts = &report.counts;
        writeln!(
            f,
            "frames {}, of which snappy {}: recompressed exactly {}, rebuilt from side information {}, kept raw {}",
            counts.frames,
            counts.snappy_frames,
            counts.snappy_recompressed,
            counts.snappy_side_info,
            counts.snappy_kept_raw
        )?;
        if report.tail() > 0 {
            writeln!(
                f,
                "NOT UNDERSTOOD: {} bytes ({:.2}% of the file) are not complete frames and are stored as opaque tail",
                report.tail(),
                percent(report.tail(), report.original)
            )?;
        }
        if counts.snappy_kept_raw > 0 {
            writeln!(
                f,
                "NOT UNDERSTOOD: {} snappy frames ({} bytes) could not be taken apart and are stored compressed",
                counts.snappy_kept_raw,
                report.column(snappy::column::KEPT_RAW).0
            )?;
        }
        if counts.codec_fallbacks > 0 {
            writeln!(
                f,
                "NOT UNDERSTOOD: {} frame bodies were refused by the {} codec and are stored raw; the first: {}",
                counts.codec_fallbacks,
                report.level.name(),
                counts
                    .first_fallback
                    .as_deref()
                    .unwrap_or("no reason given")
            )?;
        }
        if report.verified {
            write!(
                f,
                "pack {:.1} s, verify {:.1} s",
                report.pack_time.as_secs_f64(),
                report.verify_time.as_secs_f64()
            )
        } else {
            write!(
                f,
                "pack {:.1} s, NOT VERIFIED: run verify on the archive before trusting it",
                report.pack_time.as_secs_f64()
            )
        }
    }
}

fn codecs_text(codecs: &[KnownCodec]) -> String {
    codecs
        .iter()
        .map(|known| format!("codec     {}, {}\n", known.codec, known.name))
        .collect()
}

pub fn info_text(info: &Info) -> String {
    let verified = if info.verified {
        "yes, restored and compared by pack"
    } else {
        "NO: packed with --no-verify; run verify before trusting it"
    };
    let mut text = format!(
        "original  {:>12} bytes  sha256 {}\narchive   {:>12} bytes\nlevel     {}\nprofile   {}\nverified  {verified}\nformat    experimental, container version {}\nwritten   by version {}\n{}\n{:<26}{:>9}{:>13}{:>13}\n",
        info.original,
        hex(&info.sha256),
        info.archive,
        info.level.name(),
        info.profile.name(),
        info.container_version,
        info.written_by,
        codecs_text(&info.codecs),
        "column",
        "coding",
        "raw bytes",
        "coded bytes"
    );
    for column in &info.columns {
        text.push_str(&format!(
            "{:<26}{:>9}{:>13}{:>13}\n",
            column_name(column.key),
            column.coding.name(),
            column.raw,
            column.coded
        ));
    }
    if info.columns.iter().any(|c| c.key.layer == Layer::Entity) {
        text.push_str(
            "\nEntity columns are named by number here: their names come from walking\nthe replay, which `pack` does and `info` does not.\n",
        );
    }
    text
}
