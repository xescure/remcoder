use std::collections::BTreeMap;

use lzma_rust2::{LzmaOptions, LzmaWriter};
use rayon::prelude::*;
use rustc_hash::FxHashMap;

use super::WalkError;
use super::predict::{Kind, SERIES_PREDICTORS, SeriesWalk};

use crate::columns::{
    ColumnKey, ColumnReader, ColumnWriter, IntBytes, JoinError, Layer, SplitError,
};
use crate::varint;

pub type SeriesKey = (i32, u64);

pub const SERIES_LENGTHS_FLAG: u64 = 1 << 62;

pub fn lengths_key(key: ColumnKey) -> ColumnKey {
    ColumnKey::new(Layer::Entity, key.id | SERIES_LENGTHS_FLAG)
}

#[derive(Default)]
struct StashColumn {
    series_number: FxHashMap<SeriesKey, u32>,
    series_leb128_rows_and_count: Vec<(Vec<u8>, u32)>,
    rows: usize,
    kind: Kind,
}

#[derive(Default)]
pub struct Stash {
    columns_in_key_order: BTreeMap<ColumnKey, StashColumn>,
}

impl Stash {
    pub fn push(&mut self, key: ColumnKey, kind: Kind, series: SeriesKey, value: u64) {
        let column = self
            .columns_in_key_order
            .entry(key)
            .or_insert_with(|| StashColumn {
                kind,
                ..StashColumn::default()
            });
        let next = column.series_leb128_rows_and_count.len() as u32;
        let at = *column.series_number.entry(series).or_insert(next);
        if at == next {
            column.series_leb128_rows_and_count.push((Vec::new(), 0));
        }
        if let Some((packed, rows)) = column.series_leb128_rows_and_count.get_mut(at as usize) {
            varint::write(packed, value);
            *rows += 1;
            column.rows += 1;
        }
    }

    pub fn finish(&mut self, out: &mut dyn ColumnWriter) -> Result<(), SplitError> {
        let columns: Vec<(ColumnKey, StashColumn)> = std::mem::take(&mut self.columns_in_key_order)
            .into_iter()
            .collect();
        let finished: Vec<(ColumnKey, Finished)> = columns
            .into_par_iter()
            .map(|(key, column)| Ok((key, Finished::of(column)?)))
            .collect::<Result<_, SplitError>>()?;
        for (key, column) in finished {
            let lengths = lengths_key(key);
            out.push_int(lengths, column.predictor as u64)?;
            out.push_int(lengths, column.rows_per_series.len() as u64)?;
            for n in column.rows_per_series {
                out.push_int(lengths, u64::from(n))?;
            }
            out.push_ints(key, column.residuals)?;
        }
        Ok(())
    }
}

struct Finished {
    predictor: usize,
    rows_per_series: Vec<u32>,
    residuals: IntBytes,
}

impl Finished {
    fn of(column: StashColumn) -> Result<Self, SplitError> {
        let corrupt = || SplitError::unsupported(Layer::Entity, "stashed row does not decode");
        let predictor = match column.kind.predicts() {
            true => predictor_with_smallest_lzma_sample(&column).ok_or_else(corrupt)?,
            false => 0,
        };
        let rows_per_series = column
            .series_leb128_rows_and_count
            .iter()
            .map(|&(_, n)| n)
            .collect();
        let mut walk = SeriesWalk::new(column.kind, predictor);
        let mut residuals = IntBytes::default();
        for (packed, _) in column.series_leb128_rows_and_count {
            walk.next_series();
            let mut rest = packed.as_slice();
            while !rest.is_empty() {
                let row = varint::take(&mut rest).ok_or_else(corrupt)?;
                residuals.push(walk.encode(row));
            }
        }
        Ok(Self {
            predictor,
            rows_per_series,
            residuals,
        })
    }
}

const PREDICTOR_SAMPLE_ROWS: usize = 2 << 20;
const PREDICTOR_SAMPLE_WINDOWS_SPREAD_OVER_COLUMN: usize = 64;

fn narrowest_fixed_width(largest: u64) -> usize {
    match largest {
        0..=0xff => 1,
        0x100..=0xffff => 2,
        0x1_0000..=0xffff_ffff => 4,
        _ => 8,
    }
}

fn predictor_with_smallest_lzma_sample(column: &StashColumn) -> Option<usize> {
    let costs = (0..SERIES_PREDICTORS)
        .into_par_iter()
        .map(|predictor| lzma_sample_cost(column, predictor))
        .collect::<Option<Vec<usize>>>()?;
    (0..SERIES_PREDICTORS).min_by_key(|&i| (costs[i], i))
}

fn lzma_sample_cost(column: &StashColumn, predictor: usize) -> Option<usize> {
    let rows = column.rows;
    let windows = PREDICTOR_SAMPLE_WINDOWS_SPREAD_OVER_COLUMN;
    let window = (PREDICTOR_SAMPLE_ROWS / windows).max(1);
    let stretch = (rows / windows).max(1);
    let sampled = |r: usize| rows <= PREDICTOR_SAMPLE_ROWS || r % stretch < window;
    let mut sample: Vec<u64> = Vec::new();
    let mut largest = 0u64;
    let mut row = 0usize;
    let mut walk = SeriesWalk::new(column.kind, predictor);
    for (packed, _) in &column.series_leb128_rows_and_count {
        walk.next_series();
        let mut rest = packed.as_slice();
        while !rest.is_empty() {
            let r = walk.encode(varint::take(&mut rest)?);
            largest = largest.max(r);
            if sampled(row) {
                sample.push(r);
            }
            row += 1;
        }
    }
    let mut leb = Vec::with_capacity(sample.len() * 2);
    sample.iter().for_each(|&r| varint::write(&mut leb, r));
    let width = narrowest_fixed_width(largest);
    let fixed: Vec<u8> = sample
        .iter()
        .flat_map(|r| r.to_le_bytes().into_iter().take(width))
        .collect();
    Some(compressed_len(&leb)?.min(compressed_len(&fixed)?))
}

fn compressed_len(raw: &[u8]) -> Option<usize> {
    use std::io::Write;
    let mut options = LzmaOptions::with_preset(1);
    options.dict_size = (raw.len() as u32).clamp(4096, 8 << 20);
    let mut writer = LzmaWriter::new_no_header(Vec::new(), &options, false).ok()?;
    writer.write_all(raw).ok()?;
    writer.finish().ok().map(|out| out.len())
}

#[derive(Clone, Copy)]
struct Cursor {
    column: u32,
    left: u32,
    offset: usize,
}

struct Loaded {
    leb128_rows_series_after_series: Vec<u8>,
    next_row_offset_and_rows_left: Vec<(usize, u32)>,
    series_numbered_in_first_appearance_order: u32,
}

#[derive(Default)]
pub struct Grouped {
    columns: Vec<Loaded>,
    by_key: FxHashMap<ColumnKey, u32>,
    cursors_per_entity: FxHashMap<i32, FxHashMap<(ColumnKey, u64), Cursor>>,
}

impl Grouped {
    fn load(cols: &mut ColumnReader<'_>, key: ColumnKey, kind: Kind) -> Result<Loaded, JoinError> {
        let lengths = lengths_key(key);
        let which = cols.count(lengths)?;
        if which >= SERIES_PREDICTORS || (which != 0 && !kind.predicts()) {
            return Err(JoinError::invalid(Layer::Entity, "unknown predictor"));
        }
        let series = cols.count(lengths)?;
        let counts = (0..series)
            .map(|_| {
                let n = cols.int(lengths)?;
                u32::try_from(n).map_err(|_| JoinError::invalid(Layer::Entity, "series too long"))
            })
            .collect::<Result<Vec<u32>, _>>()?;
        let mut packed = Vec::new();
        let mut cursors = Vec::with_capacity(series);
        let mut walk = SeriesWalk::new(kind, which);
        for &n in &counts {
            cursors.push((packed.len(), n));
            walk.next_series();
            for _ in 0..n {
                varint::write(&mut packed, walk.decode(cols.int(key)?));
            }
        }
        packed.shrink_to_fit();
        Ok(Loaded {
            leb128_rows_series_after_series: packed,
            next_row_offset_and_rows_left: cursors,
            series_numbered_in_first_appearance_order: 0,
        })
    }

    fn cursor_of_series_met_first(
        &mut self,
        cols: &mut ColumnReader<'_>,
        key: ColumnKey,
        kind: Kind,
    ) -> Result<Cursor, WalkError> {
        let column = match self.by_key.get(&key) {
            Some(&c) => c,
            None => {
                let c = self.columns.len() as u32;
                self.columns
                    .push(Self::load(cols, key, kind).map_err(WalkError::Read)?);
                self.by_key.insert(key, c);
                c
            }
        };
        let loaded = &mut self.columns[column as usize];
        let at = loaded.series_numbered_in_first_appearance_order as usize;
        loaded.series_numbered_in_first_appearance_order += 1;
        let &(offset, left) = loaded
            .next_row_offset_and_rows_left
            .get(at)
            .ok_or(WalkError::Read(JoinError::Exhausted(key)))?;
        Ok(Cursor {
            column,
            left,
            offset,
        })
    }

    pub fn take(
        &mut self,
        cols: &mut ColumnReader<'_>,
        key: ColumnKey,
        kind: Kind,
        series: SeriesKey,
    ) -> Result<u64, WalkError> {
        let exhausted = || WalkError::Read(JoinError::Exhausted(key));
        let (ent, slot) = series;
        let found = self
            .cursors_per_entity
            .get_mut(&ent)
            .and_then(|e| e.get_mut(&(key, slot)));
        let cursor = match found {
            Some(cursor) => cursor,
            None => {
                let cursor = self.cursor_of_series_met_first(cols, key, kind)?;
                self.cursors_per_entity
                    .entry(ent)
                    .or_default()
                    .entry((key, slot))
                    .or_insert(cursor)
            }
        };
        if cursor.left == 0 {
            return Err(exhausted());
        }
        cursor.left -= 1;
        let packed = &self.columns[cursor.column as usize].leb128_rows_series_after_series;
        read_leb(packed, &mut cursor.offset).ok_or_else(exhausted)
    }
}

fn read_leb(packed: &[u8], at: &mut usize) -> Option<u64> {
    let first = *packed.get(*at)?;
    *at += 1;
    if first < 0x80 {
        return Some(u64::from(first));
    }
    let mut v = u64::from(first & 0x7f);
    let mut shift = 7;
    loop {
        let b = *packed.get(*at)?;
        *at += 1;
        v |= u64::from(b & 0x7f).checked_shl(shift)?;
        if b < 0x80 {
            return Some(v);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::columns::Columns;
    use crate::entity::bits::{Num, Site};

    #[test]
    fn rows_come_back_per_series_in_arrival_order() {
        let a = ColumnKey::new(Layer::Entity, 7);
        let arrivals = [
            ((1, 0), 10),
            ((2, 0), 20),
            ((1, 0), 11),
            ((1, 5), 30),
            ((2, 0), 21),
            ((1, 0), 12),
        ];
        let mut stash = Stash::default();
        arrivals
            .iter()
            .for_each(|&(s, v)| stash.push(a, Kind::default(), s, v));
        let mut cols = Columns::default();
        stash.finish(&mut cols).expect("finish");
        let mut reader = ColumnReader::new(&cols);
        let mut grouped = Grouped::default();
        for &(s, v) in &arrivals {
            assert_eq!(
                grouped
                    .take(&mut reader, a, Kind::default(), s)
                    .expect("row"),
                v
            );
        }
        reader.finish().expect("all read");
    }

    const CURVE: ColumnKey = ColumnKey::new(Layer::Entity, 1);
    const STEPS: ColumnKey = ColumnKey::new(Layer::Entity, 2);
    const NOISE: ColumnKey = ColumnKey::new(Layer::Entity, 3);
    const NOT_PREDICTED: ColumnKey = ColumnKey::new(Layer::Entity, 4);

    fn kind(width: u8) -> Kind {
        Kind::of(&Site {
            is_field_value: true,
            width,
            num: Num::ModularUint,
            ..Site::new(9, 1)
        })
    }

    fn curves_steps_noise_and_plain_rows() -> Vec<(ColumnKey, Kind, SeriesKey, u64)> {
        let mut noise = 7u64;
        (0..4000u64)
            .flat_map(|i| {
                noise = noise
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                let ent = (i % 5) as i32;
                let n = i / 5;
                let base = u64::from(ent.unsigned_abs());
                [
                    (CURVE, kind(20), (ent, 0), (base * 1000 + n * n) & 0xf_ffff),
                    (STEPS, kind(12), (ent, 1), (base * 100 + n / 50) & 0xfff),
                    (NOISE, kind(16), (ent, 0), noise >> 48),
                    (NOT_PREDICTED, Kind::default(), (ent, 0), n % 7),
                ]
            })
            .collect()
    }

    fn finished_on(threads: usize, rows: &[(ColumnKey, Kind, SeriesKey, u64)]) -> Columns {
        let mut stash = Stash::default();
        rows.iter()
            .for_each(|&(key, kind, series, value)| stash.push(key, kind, series, value));
        let mut cols = Columns::default();
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .expect("pool")
            .install(|| stash.finish(&mut cols))
            .expect("finish");
        cols
    }

    #[test]
    fn each_column_gets_its_best_predictor_the_same_on_one_thread_and_on_many() {
        let rows = curves_steps_noise_and_plain_rows();
        let cols = finished_on(1, &rows);
        assert_eq!(cols, finished_on(4, &rows));
        let predictor = |key| match &cols.0[&lengths_key(key)] {
            crate::columns::Column::Ints(ints) => ints[0],
            other => panic!("{other:?}"),
        };
        assert_eq!([CURVE, STEPS, NOT_PREDICTED].map(predictor), [2, 1, 0]);
        let mut reader = ColumnReader::new(&cols);
        let mut grouped = Grouped::default();
        for &(key, kind, series, value) in &rows {
            assert_eq!(
                grouped.take(&mut reader, key, kind, series).expect("row"),
                value
            );
        }
        reader.finish().expect("all read");
    }
}
