use rustc_hash::FxHashMap;

use super::WalkError;
use super::bits::{CATEGORY_WIDTH, Num, Sink, Site, Source, VARINT_WIDTH, mask};

#[derive(Clone, Copy, Default)]
struct Series {
    last: u64,
    before: u64,
    seen: u8,
}

const ONLINE_PREDICTORS: usize = 3;

#[derive(Clone, Copy, Default)]
struct ColumnStats {
    last: u64,
    decaying_residual_sixteenth_bits: [u32; ONLINE_PREDICTORS],
}

#[derive(Clone, Default)]
pub struct Model {
    series: FxHashMap<(u32, u16, i32, u64), Series>,
    columns: FxHashMap<(u32, u16), ColumnStats>,
}

fn modulus(width: u8) -> u64 {
    match width {
        VARINT_WIDTH => u64::MAX,
        w => mask(u32::from(w)),
    }
}

fn zigzag_difference(v: u64, p: u64, width: u8) -> u64 {
    let m = modulus(width);
    let d = v.wrapping_sub(p) & m;
    let bits = 64 - m.leading_zeros();
    let sign_extended = ((d << (64 - bits)) as i64) >> (64 - bits);
    ((sign_extended << 1) ^ (sign_extended >> 63)) as u64 & m
}

fn add_zigzag_difference(r: u64, p: u64, width: u8) -> u64 {
    let signed = (r >> 1) as i64 ^ -((r & 1) as i64);
    p.wrapping_add(signed as u64) & modulus(width)
}

fn unzigzag(v: u64) -> u64 {
    ((v >> 1) as i64 ^ -((v & 1) as i64)) as u64
}

fn zigzag(v: u64) -> u64 {
    let s = v as i64;
    ((s << 1) ^ (s >> 63)) as u64
}

fn bit_len(v: u64) -> u32 {
    64 - v.leading_zeros()
}

fn to_predicting_arithmetic(num: Num, token: u64) -> u64 {
    match num {
        Num::ZigzagSigned => unzigzag(token),
        Num::ModularUint | Num::F32Bits => token,
    }
}

fn from_predicting_arithmetic(num: Num, v: u64) -> u64 {
    match num {
        Num::ZigzagSigned => zigzag(v),
        Num::ModularUint | Num::F32Bits => v,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kind {
    width: u8,
    num: Num,
}

pub const SERIES_PREDICTORS: usize = 3;

impl Kind {
    pub fn of(site: &Site) -> Self {
        match site.is_field_value && site.width > 0 && site.width != CATEGORY_WIDTH {
            true => Self {
                width: site.width,
                num: site.num,
            },
            false => Self::default(),
        }
    }

    pub fn predicts(self) -> bool {
        self.width > 0
    }

    fn predict(
        self,
        which: usize,
        last: Option<u64>,
        before: Option<u64>,
        column_last: u64,
    ) -> u64 {
        let prev = last.unwrap_or(column_last);
        match (which, last, before, self.num) {
            (0, ..) => 0,
            (2, Some(a), Some(b), Num::F32Bits) => {
                let (a, b) = (f32::from_bits(a as u32), f32::from_bits(b as u32));
                let p = a + (a - b);
                match p.is_finite() {
                    true => u64::from(p.to_bits()),
                    false => prev,
                }
            }
            (2, Some(a), Some(b), _) => a.wrapping_add(a.wrapping_sub(b)) & modulus(self.width),
            _ => prev,
        }
    }
}

pub struct SeriesWalk {
    kind: Kind,
    which: usize,
    last: Option<u64>,
    before: Option<u64>,
    column_last: u64,
}

impl SeriesWalk {
    pub fn new(kind: Kind, which: usize) -> Self {
        Self {
            kind,
            which,
            last: None,
            before: None,
            column_last: 0,
        }
    }

    pub fn next_series(&mut self) {
        (self.last, self.before) = (None, None);
    }

    fn step(&mut self, v: u64) {
        (self.last, self.before) = (Some(v), self.last);
        self.column_last = v;
    }

    pub fn encode(&mut self, token: u64) -> u64 {
        if !self.kind.predicts() {
            return token;
        }
        let v = to_predicting_arithmetic(self.kind.num, token);
        let p = self
            .kind
            .predict(self.which, self.last, self.before, self.column_last);
        self.step(v);
        zigzag_difference(v, p, self.kind.width)
    }

    pub fn decode(&mut self, residual: u64) -> u64 {
        if !self.kind.predicts() {
            return residual;
        }
        let p = self
            .kind
            .predict(self.which, self.last, self.before, self.column_last);
        let v = add_zigzag_difference(residual, p, self.kind.width);
        self.step(v);
        from_predicting_arithmetic(self.kind.num, v)
    }
}

impl Model {
    fn predicted_online(site: &Site) -> bool {
        site.is_field_value && site.width > 0 && !site.stored_per_series
    }

    fn predictions(&self, site: &Site) -> ([u64; ONLINE_PREDICTORS], ColumnStats) {
        let column = self
            .columns
            .get(&(site.group, site.part))
            .copied()
            .unwrap_or_default();
        let series = self
            .series
            .get(&(site.group, site.part, site.ent, site.slot))
            .copied()
            .unwrap_or_default();
        let prev = match series.seen {
            0 => column.last,
            _ => series.last,
        };
        let lin = match (series.seen, site.num) {
            (0 | 1, _) => prev,
            (_, Num::F32Bits) => {
                let (a, b) = (
                    f32::from_bits(series.last as u32),
                    f32::from_bits(series.before as u32),
                );
                let p = a + (a - b);
                match p.is_finite() {
                    true => u64::from(p.to_bits()),
                    false => prev,
                }
            }
            _ => {
                series
                    .last
                    .wrapping_add(series.last.wrapping_sub(series.before))
                    & modulus(site.width)
            }
        };
        ([0, prev, lin], column)
    }

    fn cheapest_recent_predictor(column: &ColumnStats) -> usize {
        (0..ONLINE_PREDICTORS)
            .min_by_key(|&i| (column.decaying_residual_sixteenth_bits[i], i))
            .unwrap_or(0)
    }

    fn learn_true_value(
        &mut self,
        site: &Site,
        v: u64,
        predictions: [u64; ONLINE_PREDICTORS],
        mut column: ColumnStats,
    ) {
        let costs = column.decaying_residual_sixteenth_bits.iter_mut();
        for (cost, p) in costs.zip(predictions) {
            *cost = *cost - (*cost >> 4) + 16 * bit_len(zigzag_difference(v, p, site.width));
        }
        column.last = v;
        self.columns.insert((site.group, site.part), column);
        let series = self
            .series
            .entry((site.group, site.part, site.ent, site.slot))
            .or_default();
        *series = Series {
            last: v,
            before: series.last,
            seen: series.seen.saturating_add(1),
        };
    }

    fn category_zero_for_repeat_else_plus_one(
        &mut self,
        site: &Site,
        token: u64,
        encode: bool,
    ) -> u64 {
        let (predictions, column) = self.predictions(site);
        let p = predictions[1];
        let v = match (encode, token) {
            (true, _) => token,
            (false, 0) => p,
            (false, r) => r - 1,
        };
        self.learn_true_value(site, v, predictions, column);
        match encode {
            true if v == p => 0,
            true => v + 1,
            false => v,
        }
    }

    pub fn encode(&mut self, site: &Site, v: u64) -> u64 {
        if let Some(p) = site.cross_field_prediction {
            return zigzag_difference(v, p, site.width);
        }
        if !Self::predicted_online(site) {
            return v;
        }
        let v = to_predicting_arithmetic(site.num, v);
        if site.width == CATEGORY_WIDTH {
            return self.category_zero_for_repeat_else_plus_one(site, v, true);
        }
        let (predictions, column) = self.predictions(site);
        let p = predictions[Self::cheapest_recent_predictor(&column)];
        let r = zigzag_difference(v, p, site.width);
        self.learn_true_value(site, v, predictions, column);
        r
    }

    pub fn decode(&mut self, site: &Site, r: u64) -> u64 {
        if let Some(p) = site.cross_field_prediction {
            return add_zigzag_difference(r, p, site.width);
        }
        if !Self::predicted_online(site) {
            return r;
        }
        if site.width == CATEGORY_WIDTH {
            return self.category_zero_for_repeat_else_plus_one(site, r, false);
        }
        let (predictions, column) = self.predictions(site);
        let p = predictions[Self::cheapest_recent_predictor(&column)];
        let v = add_zigzag_difference(r, p, site.width);
        self.learn_true_value(site, v, predictions, column);
        from_predicting_arithmetic(site.num, v)
    }
}

pub struct Predict<'a, S> {
    pub model: &'a mut Model,
    pub inner: S,
}

impl<S: Sink> Sink for Predict<'_, S> {
    fn put(&mut self, site: Site, value: u64) -> Result<(), WalkError> {
        let residual = self.model.encode(&site, value);
        self.inner.put(site, residual)
    }
}

pub struct Unpredict<'a, S> {
    pub model: &'a mut Model,
    pub inner: S,
}

impl<S: Source> Source for Unpredict<'_, S> {
    fn take(&mut self, site: Site) -> Result<u64, WalkError> {
        let residual = self.inner.take(site)?;
        Ok(self.model.decode(&site, residual))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zigzag_difference_round_trips_at_every_width() {
        for width in (1..=64).chain([VARINT_WIDTH]) {
            let m = modulus(width);
            for (v, p) in [
                (0, 0),
                (1, 0),
                (0, 1),
                (m, 0),
                (0, m),
                (m / 2, m / 2 + 1),
                (5 & m, 3 & m),
            ] {
                let r = zigzag_difference(v, p, width);
                assert!(r <= m, "width {width}");
                assert_eq!(
                    add_zigzag_difference(r, p, width),
                    v,
                    "width {width} v {v} p {p}"
                );
            }
        }
    }

    #[test]
    fn model_round_trips_a_series() {
        let site = Site {
            is_field_value: true,
            stored_per_series: true,
            width: 12,
            ..Site::new(20, 3)
        };
        let values = [100u64, 110, 120, 130, 4095, 0, 7, 7, 7];
        let mut enc = Model::default();
        let mut dec = Model::default();
        for v in values {
            let r = enc.encode(&site, v);
            assert_eq!(dec.decode(&site, r), v);
        }
    }
}
