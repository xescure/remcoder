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

type SiteKey = (ColumnKey, i32, u64);

const NO_HANDLE: u32 = u32::MAX;

struct Entry<T> {
    site: SiteKey,
    recent_successors: [u32; 2],
    value: T,
}

struct SeriesTable<T> {
    entries: Vec<Entry<T>>,
    by_site: FxHashMap<SiteKey, u32>,
    previous: u32,
}

impl<T> Default for SeriesTable<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            by_site: FxHashMap::default(),
            previous: NO_HANDLE,
        }
    }
}

impl<T> SeriesTable<T> {
    fn is_at(&self, handle: u32, site: &SiteKey) -> bool {
        self.entries
            .get(handle as usize)
            .is_some_and(|e| e.site == *site)
    }

    fn find(&self, site: &SiteKey) -> Option<u32> {
        let [first, second] = self
            .entries
            .get(self.previous as usize)
            .map_or([NO_HANDLE; 2], |e| e.recent_successors);
        match () {
            () if self.is_at(first, site) => Some(first),
            () if self.is_at(second, site) => Some(second),
            () => self.by_site.get(site).copied(),
        }
    }

    fn follow(&mut self, handle: u32) {
        if let Some(e) = self.entries.get_mut(self.previous as usize)
            && e.recent_successors[0] != handle
        {
            e.recent_successors = [handle, e.recent_successors[0]];
        }
        self.previous = handle;
    }

    fn series<E>(
        &mut self,
        site: SiteKey,
        first_met: impl FnOnce(u32) -> Result<T, E>,
    ) -> Result<Option<&mut T>, E> {
        let handle = match self.find(&site) {
            Some(known) => known,
            None => {
                let new = self.entries.len() as u32;
                let value = first_met(new)?;
                self.entries.push(Entry {
                    site,
                    recent_successors: [NO_HANDLE; 2],
                    value,
                });
                self.by_site.insert(site, new);
                new
            }
        };
        self.follow(handle);
        Ok(self.value_mut(handle))
    }

    fn value_mut(&mut self, handle: u32) -> Option<&mut T> {
        self.entries.get_mut(handle as usize).map(|e| &mut e.value)
    }
}

struct StashColumn {
    key: ColumnKey,
    kind: Kind,
    handles_in_first_appearance_order: Vec<u32>,
}

#[derive(Default)]
struct StashSeries {
    rows: u32,
    leb128_rows: Vec<u8>,
}

struct GroupedColumn {
    kind: Kind,
    rows_per_series: Vec<u32>,
    leb128_rows_series_after_series: Vec<u8>,
}

impl GroupedColumn {
    fn rows(&self) -> usize {
        self.rows_per_series.iter().map(|&n| n as usize).sum()
    }

    fn each_residual(&self, predictor: usize, mut f: impl FnMut(u64)) -> Option<()> {
        let mut walk = SeriesWalk::new(self.kind, predictor);
        let mut rest = self.leb128_rows_series_after_series.as_slice();
        for &n in &self.rows_per_series {
            walk.next_series();
            for _ in 0..n {
                f(walk.encode(varint::take(&mut rest)?));
            }
        }
        Some(())
    }

    fn residuals_that_give_their_rows_back(
        &self,
        predictor: usize,
    ) -> Result<IntBytes, SplitError> {
        let corrupt = || SplitError::unsupported(Layer::Entity, "stashed row does not decode");
        let mut walk = SeriesWalk::new(self.kind, predictor);
        let mut inverse = SeriesWalk::new(self.kind, predictor);
        let mut rest = self.leb128_rows_series_after_series.as_slice();
        let mut residuals = IntBytes::default();
        for &n in &self.rows_per_series {
            walk.next_series();
            inverse.next_series();
            for _ in 0..n {
                let row = varint::take(&mut rest).ok_or_else(corrupt)?;
                let residual = walk.encode(row);
                if inverse.decode(residual) != row {
                    return Err(SplitError::unsupported(
                        Layer::Entity,
                        "a series predictor does not give its row back",
                    ));
                }
                residuals.push(residual);
            }
        }
        Ok(residuals)
    }
}

impl StashColumn {
    fn grouped(&self, series: &mut SeriesTable<StashSeries>) -> Option<GroupedColumn> {
        let mut rows_per_series = Vec::with_capacity(self.handles_in_first_appearance_order.len());
        let mut packed = Vec::new();
        for &h in &self.handles_in_first_appearance_order {
            let one = std::mem::take(series.value_mut(h)?);
            rows_per_series.push(one.rows);
            packed.extend_from_slice(&one.leb128_rows);
        }
        Some(GroupedColumn {
            kind: self.kind,
            rows_per_series,
            leb128_rows_series_after_series: packed,
        })
    }
}

#[derive(Default)]
pub struct Stash {
    columns: Vec<StashColumn>,
    column_by_key: FxHashMap<ColumnKey, u32>,
    series: SeriesTable<StashSeries>,
    kind_offered_first_by_key: FxHashMap<ColumnKey, Kind>,
}

impl Stash {
    pub fn keeps_one_kind_per_column(
        &mut self,
        rows: impl IntoIterator<Item = (ColumnKey, Kind)>,
    ) -> bool {
        let first = &mut self.kind_offered_first_by_key;
        rows.into_iter()
            .all(|(key, kind)| *first.entry(key).or_insert(kind) == kind)
    }

    pub fn push(&mut self, key: ColumnKey, kind: Kind, series: SeriesKey, value: u64) {
        let columns = &mut self.columns;
        let column_by_key = &mut self.column_by_key;
        let found = self.series.series((key, series.0, series.1), |handle| {
            let column = *column_by_key.entry(key).or_insert_with(|| {
                columns.push(StashColumn {
                    key,
                    kind,
                    handles_in_first_appearance_order: Vec::new(),
                });
                columns.len() as u32 - 1
            });
            if let Some(c) = columns.get_mut(column as usize) {
                c.handles_in_first_appearance_order.push(handle);
            }
            Ok::<_, std::convert::Infallible>(StashSeries::default())
        });
        if let Ok(Some(series)) = found {
            varint::write(&mut series.leb128_rows, value);
            series.rows += 1;
        }
    }

    pub fn finish(&mut self, out: &mut dyn ColumnWriter) -> Result<(), SplitError> {
        let corrupt = || SplitError::unsupported(Layer::Entity, "stashed row does not decode");
        let mut columns = std::mem::take(&mut self.columns);
        let mut series = std::mem::take(&mut self.series);
        self.column_by_key.clear();
        columns.sort_unstable_by_key(|c| c.key);
        let grouped: Vec<(ColumnKey, GroupedColumn)> = columns
            .iter()
            .map(|c| Some((c.key, c.grouped(&mut series)?)))
            .collect::<Option<_>>()
            .ok_or_else(corrupt)?;
        drop(series);
        let finished: Vec<(ColumnKey, Finished)> = grouped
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
    fn of(column: GroupedColumn) -> Result<Self, SplitError> {
        let corrupt = || SplitError::unsupported(Layer::Entity, "stashed row does not decode");
        let predictor = match column.kind.predicts() {
            true => predictor_with_smallest_compressed_sample(&column).ok_or_else(corrupt)?,
            false => 0,
        };
        let residuals = column.residuals_that_give_their_rows_back(predictor)?;
        Ok(Self {
            predictor,
            rows_per_series: column.rows_per_series,
            residuals,
        })
    }
}

const PREDICTOR_SAMPLE_ROWS: usize = 2 << 20;
const PREDICTOR_SAMPLE_WINDOWS_SPREAD_OVER_COLUMN: usize = 64;
const PREDICTOR_TRIAL_ZSTD_LEVEL: i32 = 6;

fn narrowest_fixed_width(largest: u64) -> usize {
    match largest {
        0..=0xff => 1,
        0x100..=0xffff => 2,
        0x1_0000..=0xffff_ffff => 4,
        _ => 8,
    }
}

fn predictor_with_smallest_compressed_sample(column: &GroupedColumn) -> Option<usize> {
    let costs = (0..SERIES_PREDICTORS)
        .into_par_iter()
        .map(|predictor| compressed_sample_cost(column, predictor))
        .collect::<Option<Vec<usize>>>()?;
    (0..SERIES_PREDICTORS).min_by_key(|&i| (costs[i], i))
}

fn compressed_sample_cost(column: &GroupedColumn, predictor: usize) -> Option<usize> {
    let rows = column.rows();
    let windows = PREDICTOR_SAMPLE_WINDOWS_SPREAD_OVER_COLUMN;
    let window = (PREDICTOR_SAMPLE_ROWS / windows).max(1);
    let stretch = (rows / windows).max(1);
    let sampled = |r: usize| rows <= PREDICTOR_SAMPLE_ROWS || r % stretch < window;
    let mut sample: Vec<u64> = Vec::new();
    let mut largest = 0u64;
    let mut row = 0usize;
    column.each_residual(predictor, |r| {
        largest = largest.max(r);
        if sampled(row) {
            sample.push(r);
        }
        row += 1;
    })?;
    let mut leb = Vec::with_capacity(sample.len() * 2);
    sample.iter().for_each(|&r| varint::write(&mut leb, r));
    let width = narrowest_fixed_width(largest);
    let fixed: Vec<u8> = sample
        .iter()
        .flat_map(|r| r.to_le_bytes().into_iter().take(width))
        .collect();
    let mut compressor = zstd::bulk::Compressor::new(PREDICTOR_TRIAL_ZSTD_LEVEL).ok()?;
    let leb = compressor.compress(&leb).ok()?.len();
    let fixed = compressor.compress(&fixed).ok()?.len();
    Some(leb.min(fixed))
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
    cursors: SeriesTable<Cursor>,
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
        columns: &mut Vec<Loaded>,
        by_key: &mut FxHashMap<ColumnKey, u32>,
        cols: &mut ColumnReader<'_>,
        key: ColumnKey,
        kind: Kind,
    ) -> Result<Cursor, WalkError> {
        let column = match by_key.get(&key) {
            Some(&c) => c,
            None => {
                let c = columns.len() as u32;
                columns.push(Self::load(cols, key, kind).map_err(WalkError::Read)?);
                by_key.insert(key, c);
                c
            }
        };
        let loaded = columns
            .get_mut(column as usize)
            .ok_or(WalkError::Read(JoinError::Exhausted(key)))?;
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
        let columns = &mut self.columns;
        let by_key = &mut self.by_key;
        let cursor = self
            .cursors
            .series((key, series.0, series.1), |_| {
                Self::cursor_of_series_met_first(columns, by_key, cols, key, kind)
            })?
            .ok_or_else(exhausted)?;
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
    fn a_column_keeps_the_kind_of_the_first_rows_offered_and_refuses_rows_of_another() {
        let key = ColumnKey::new(Layer::Entity, 7);
        let mut checked = Stash::default();
        assert!(checked.keeps_one_kind_per_column([(key, kind(1))]));
        assert!(checked.keeps_one_kind_per_column([(key, kind(1)), (key, kind(1))]));
        assert!(!checked.keeps_one_kind_per_column([(key, kind(32))]));
        let other = ColumnKey::new(Layer::Entity, 8);
        assert!(!checked.keeps_one_kind_per_column([(other, kind(8)), (other, kind(16))]));
    }

    #[test]
    fn a_row_wider_than_its_column_fails_the_finish_instead_of_coming_back_masked() {
        let key = ColumnKey::new(Layer::Entity, 7);
        let mut stash = Stash::default();
        [1, 0, 300]
            .into_iter()
            .for_each(|value| stash.push(key, kind(1), (1, 0), value));
        let mut cols = Columns::default();
        assert!(stash.finish(&mut cols).is_err());
    }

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

    #[test]
    fn rows_come_back_when_the_order_of_series_changes_from_tick_to_tick() {
        let keys = [7, 8, 9].map(|id| ColumnKey::new(Layer::Entity, id));
        let mut state = 1u64;
        let arrivals: Vec<(ColumnKey, SeriesKey, u64)> = (0..300u64)
            .flat_map(|tick| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                let skip = state >> 61;
                let reversed = tick % 3 == 0;
                (0..8u64)
                    .filter(move |&i| i != skip)
                    .map(move |i| if reversed { 7 - i } else { i })
                    .map(move |i| {
                        (
                            keys[(i % 3) as usize],
                            ((i / 2) as i32, i % 2),
                            tick * 8 + i,
                        )
                    })
            })
            .collect();
        let mut stash = Stash::default();
        arrivals
            .iter()
            .for_each(|&(k, s, v)| stash.push(k, Kind::default(), s, v));
        let mut cols = Columns::default();
        stash.finish(&mut cols).expect("finish");
        let mut reader = ColumnReader::new(&cols);
        let mut grouped = Grouped::default();
        for &(k, s, v) in &arrivals {
            assert_eq!(
                grouped
                    .take(&mut reader, k, Kind::default(), s)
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
