use std::borrow::Cow;
use std::io::{self, Write};
use std::ops::Range;

use lzma_rust2::{LzmaOptions, LzmaWriter};
use rayon::prelude::*;
use thiserror::Error;
use xz_native::{RawDecoder, RawMethod, RawOptions, Status};
use zstd::zstd_safe::{CParameter, DParameter};

use crate::columns::{ColumnKey, ColumnStore, IntBytes, IntLayout, Layer, Stored};
use crate::varint;

const XZ_9_DICTIONARY: u64 = 64 << 20;
const LZMA_MIN_DICTIONARY: u64 = 4096;
const ZSTD_LEVEL: i32 = 9;
const ZSTD_DECODER_DEFAULT_MAX_WINDOW_LOG: u32 = 27;
const ZSTD_MIN_WINDOW_LOG: u32 = 10;
const MAX_GROUP_RAW_BYTES: u64 = 32 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Lzma,
    ZstdGrouped,
}

impl Method {
    pub const ALL: [Method; 2] = [Method::Lzma, Method::ZstdGrouped];

    pub const fn code(self) -> u8 {
        match self {
            Method::Lzma => 0,
            Method::ZstdGrouped => 1,
        }
    }

    pub fn from_code(code: u8) -> Option<Method> {
        Method::ALL.into_iter().find(|method| method.code() == code)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Method::Lzma => "lzma",
            Method::ZstdGrouped => "zstd grouped",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoder {
    LzmaExtreme,
    Lzma6,
    Zstd9Grouped,
}

impl Encoder {
    pub const fn method(self) -> Method {
        match self {
            Encoder::LzmaExtreme | Encoder::Lzma6 => Method::Lzma,
            Encoder::Zstd9Grouped => Method::ZstdGrouped,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Coding {
    Bytes,
    Varint,
    Fixed1,
    Fixed2,
    Fixed4,
    Fixed8,
}

impl Coding {
    const ALL: [Coding; 6] = [
        Coding::Bytes,
        Coding::Varint,
        Coding::Fixed1,
        Coding::Fixed2,
        Coding::Fixed4,
        Coding::Fixed8,
    ];

    pub const fn code(self) -> u8 {
        match self {
            Coding::Bytes => 0,
            Coding::Varint => 1,
            Coding::Fixed1 => 2,
            Coding::Fixed2 => 3,
            Coding::Fixed4 => 4,
            Coding::Fixed8 => 5,
        }
    }

    pub fn from_code(code: u8) -> Option<Coding> {
        Coding::ALL.into_iter().find(|coding| coding.code() == code)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Coding::Bytes => "bytes",
            Coding::Varint => "varint",
            Coding::Fixed1 => "fixed 1",
            Coding::Fixed2 => "fixed 2",
            Coding::Fixed4 => "fixed 4",
            Coding::Fixed8 => "fixed 8",
        }
    }

    const fn width(self) -> Option<u64> {
        match self {
            Coding::Varint => None,
            Coding::Bytes | Coding::Fixed1 => Some(1),
            Coding::Fixed2 => Some(2),
            Coding::Fixed4 => Some(4),
            Coding::Fixed8 => Some(8),
        }
    }

    const fn layout(self) -> Option<IntLayout> {
        match self {
            Coding::Bytes => None,
            Coding::Varint => Some(IntLayout::Varint),
            Coding::Fixed1 => Some(IntLayout::Fixed(1)),
            Coding::Fixed2 => Some(IntLayout::Fixed(2)),
            Coding::Fixed4 => Some(IntLayout::Fixed(4)),
            Coding::Fixed8 => Some(IntLayout::Fixed(8)),
        }
    }

    const fn fixed_for(largest: u64) -> Coding {
        match largest {
            0..=0xff => Coding::Fixed1,
            0x100..=0xffff => Coding::Fixed2,
            0x1_0000..=0xffff_ffff => Coding::Fixed4,
            _ => Coding::Fixed8,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnSize {
    pub key: ColumnKey,
    pub coding: Coding,
    pub items: u64,
    pub raw: u64,
    pub coded: u64,
}

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("compressing {key}: {source}")]
    Compress { key: ColumnKey, source: io::Error },
    #[error("compressing the column table: {0}")]
    CompressTable(#[source] io::Error),
    #[error("the column table is damaged: {0}")]
    Table(&'static str),
    #[error("{key} is damaged: {problem}")]
    Column {
        key: ColumnKey,
        problem: &'static str,
    },
}

struct Coded {
    size: ColumnSize,
    payload: Vec<u8>,
}

pub fn encode(
    columns: &ColumnStore,
    encoder: Encoder,
    out: &mut Vec<u8>,
) -> Result<Vec<ColumnSize>, BackendError> {
    let columns: Vec<(&ColumnKey, &Stored)> = columns
        .iter()
        .filter(|(_, column)| !column.is_empty())
        .collect();
    match encoder.method() {
        Method::Lzma => encode_per_column(&columns, encoder, out),
        Method::ZstdGrouped => encode_grouped(&columns, encoder, out),
    }
}

fn encode_per_column(
    columns: &[(&ColumnKey, &Stored)],
    encoder: Encoder,
    out: &mut Vec<u8>,
) -> Result<Vec<ColumnSize>, BackendError> {
    let coded: Vec<Coded> = columns
        .par_iter()
        .map(|&(&key, column)| encode_column(key, column, encoder))
        .collect::<Result<_, _>>()?;
    let sizes: Vec<ColumnSize> = coded.iter().map(|column| column.size.clone()).collect();
    write_table(&write_entries(&sizes, true), encoder, out)?;
    for column in &coded {
        out.extend_from_slice(&column.payload);
    }
    Ok(sizes)
}

fn encode_grouped(
    columns: &[(&ColumnKey, &Stored)],
    encoder: Encoder,
    out: &mut Vec<u8>,
) -> Result<Vec<ColumnSize>, BackendError> {
    let chosen: Vec<ColumnSize> = columns
        .par_iter()
        .map(|&(&key, column)| encode_column(key, column, encoder).map(|coded| coded.size))
        .collect::<Result<_, _>>()?;
    let groups = groups_of(&chosen);
    let payloads: Vec<Vec<u8>> = groups
        .par_iter()
        .map(|group| {
            let raw = columns[group.clone()]
                .iter()
                .zip(&chosen[group.clone()])
                .fold(Vec::new(), |mut raw, (&(_, column), size)| {
                    raw.extend_from_slice(&in_coding(column, size.coding));
                    raw
                });
            let compressed = compress(encoder, &raw).map_err(|source| BackendError::Compress {
                key: chosen[group.start].key,
                source,
            })?;
            Ok(smaller_of(compressed, &raw).into_owned())
        })
        .collect::<Result<_, BackendError>>()?;

    let stored: Vec<u64> = payloads
        .iter()
        .map(|payload| payload.len() as u64)
        .collect();
    let mut table = write_entries(&chosen, false);
    stored
        .iter()
        .for_each(|&len| varint::write(&mut table, len));
    write_table(&table, encoder, out)?;
    for payload in &payloads {
        out.extend_from_slice(payload);
    }
    Ok(share_streams_by_raw_length(chosen, &groups, &stored))
}

fn write_table(table: &[u8], encoder: Encoder, out: &mut Vec<u8>) -> Result<(), BackendError> {
    let stored = smaller_of(
        compress(encoder, table).map_err(BackendError::CompressTable)?,
        table,
    );
    varint::write(out, table.len() as u64);
    varint::write(out, stored.len() as u64);
    out.extend_from_slice(&stored);
    Ok(())
}

fn smaller_of(compressed: Vec<u8>, raw: &[u8]) -> Cow<'_, [u8]> {
    if compressed.len() < raw.len() {
        Cow::Owned(compressed)
    } else {
        Cow::Borrowed(raw)
    }
}

fn encode_column(key: ColumnKey, column: &Stored, encoder: Encoder) -> Result<Coded, BackendError> {
    let candidates: Vec<(Coding, Cow<'_, [u8]>)> = match column {
        Stored::Bytes(bytes) => vec![(Coding::Bytes, Cow::Borrowed(&bytes[..]))],
        Stored::Ints(ints) => {
            let fixed = Coding::fixed_for(ints.largest());
            [Coding::Varint, fixed]
                .into_iter()
                .map(|coding| (coding, ints_as(ints, coding)))
                .collect()
        }
    };
    let coded = candidates
        .par_iter()
        .map(|(coding, raw)| {
            let compressed =
                compress(encoder, raw).map_err(|source| BackendError::Compress { key, source })?;
            Ok((*coding, raw.len() as u64, smaller_of(compressed, raw)))
        })
        .collect::<Result<Vec<_>, BackendError>>()?;
    let (coding, raw, payload) = coded
        .into_iter()
        .min_by_key(|(_, _, payload)| payload.len())
        .ok_or(BackendError::Table("a column with no coding"))?;
    Ok(Coded {
        size: ColumnSize {
            key,
            coding,
            items: column.len() as u64,
            raw,
            coded: payload.len() as u64,
        },
        payload: payload.into_owned(),
    })
}

fn in_coding(column: &Stored, coding: Coding) -> Cow<'_, [u8]> {
    match column {
        Stored::Bytes(bytes) => Cow::Borrowed(&bytes[..]),
        Stored::Ints(ints) => ints_as(ints, coding),
    }
}

fn ints_as(ints: &IntBytes, coding: Coding) -> Cow<'_, [u8]> {
    if coding.layout() == Some(ints.layout()) {
        Cow::Borrowed(ints.as_bytes())
    } else {
        Cow::Owned(ints_to_bytes(ints.iter(), coding))
    }
}

fn ints_to_bytes(ints: impl Iterator<Item = u64>, coding: Coding) -> Vec<u8> {
    match coding.width() {
        None => ints.fold(Vec::new(), |mut bytes, value| {
            varint::write(&mut bytes, value);
            bytes
        }),
        Some(width) => {
            let width = width as usize;
            let mut bytes = Vec::with_capacity(ints.size_hint().0 * width);
            ints.for_each(|value| bytes.extend_from_slice(&value.to_le_bytes()[..width]));
            bytes
        }
    }
}

fn write_entries(sizes: &[ColumnSize], with_payloads: bool) -> Vec<u8> {
    let mut table = Vec::new();
    varint::write(&mut table, sizes.len() as u64);
    let mut previous: Option<ColumnKey> = None;
    for size in sizes {
        table.push(size.key.layer.code());
        table.push(size.coding.code());
        varint::write(&mut table, size.key.id - id_base(previous, size.key.layer));
        varint::write(&mut table, size.items);
        if size.coding.width().is_none() {
            varint::write(&mut table, size.raw);
        }
        if with_payloads {
            varint::write(&mut table, size.coded);
        }
        previous = Some(size.key);
    }
    table
}

fn id_base(previous: Option<ColumnKey>, layer: Layer) -> u64 {
    previous
        .filter(|previous| previous.layer == layer)
        .map_or(0, |previous| previous.id)
}

fn groups_of(sizes: &[ColumnSize]) -> Vec<Range<usize>> {
    let mut groups: Vec<Range<usize>> = Vec::new();
    let mut bytes = 0u64;
    for (i, size) in sizes.iter().enumerate() {
        match groups.last_mut() {
            Some(group)
                if sizes[group.start].key.layer == size.key.layer
                    && bytes.saturating_add(size.raw) <= MAX_GROUP_RAW_BYTES =>
            {
                group.end = i + 1;
                bytes += size.raw;
            }
            _ => {
                groups.push(i..i + 1);
                bytes = size.raw;
            }
        }
    }
    groups
}

fn share_streams_by_raw_length(
    mut sizes: Vec<ColumnSize>,
    groups: &[Range<usize>],
    stored: &[u64],
) -> Vec<ColumnSize> {
    for (group, &stored) in groups.iter().zip(stored) {
        let members = &mut sizes[group.clone()];
        let raw: u128 = members.iter().map(|size| u128::from(size.raw)).sum();
        let mut before = 0u128;
        let mut given = 0u64;
        for size in members {
            before += u128::from(size.raw);
            let upto = (before * u128::from(stored) / raw.max(1)) as u64;
            size.coded = upto - given;
            given = upto;
        }
    }
    sizes
}

struct Section<'a> {
    method: Method,
    sizes: Vec<ColumnSize>,
    streams: Vec<Stream<'a>>,
}

struct Stream<'a> {
    columns: Range<usize>,
    raw: u64,
    payload: &'a [u8],
}

fn take<'a>(rest: &mut &'a [u8], n: u64, cut: &'static str) -> Result<&'a [u8], BackendError> {
    let (head, tail) = usize::try_from(n)
        .ok()
        .and_then(|n| rest.split_at_checked(n))
        .ok_or(BackendError::Table(cut))?;
    *rest = tail;
    Ok(head)
}

fn take_varint(rest: &mut &[u8]) -> Result<u64, BackendError> {
    varint::take(rest).ok_or(BackendError::Table("a number is cut off or badly formed"))
}

fn read_section(method: Method, mut section: &[u8]) -> Result<Section<'_>, BackendError> {
    let raw_len = take_varint(&mut section)?;
    let stored_len = take_varint(&mut section)?;
    let stored = take(&mut section, stored_len, "the table is cut off")?;
    let table: Cow<'_, [u8]> = if stored_len == raw_len {
        Cow::Borrowed(stored)
    } else {
        Cow::Owned(decompress(method, stored, raw_len).map_err(BackendError::Table)?)
    };

    let mut rest = &table[..];
    let with_payloads = method == Method::Lzma;
    let mut sizes = read_entries(&mut rest, with_payloads)?;
    let groups = match method {
        Method::Lzma => (0..sizes.len()).map(|i| i..i + 1).collect(),
        Method::ZstdGrouped => groups_of(&sizes),
    };
    let stored: Vec<u64> = match method {
        Method::Lzma => sizes.iter().map(|size| size.coded).collect(),
        Method::ZstdGrouped => groups
            .iter()
            .map(|_| take_varint(&mut rest))
            .collect::<Result<_, _>>()?,
    };
    if !rest.is_empty() {
        return Err(BackendError::Table("bytes after the last entry"));
    }
    let total = stored
        .iter()
        .try_fold(0u64, |sum, &len| sum.checked_add(len));
    if total != Some(section.len() as u64) {
        return Err(BackendError::Table(
            "the payloads do not have their recorded length",
        ));
    }
    let streams = groups
        .iter()
        .zip(&stored)
        .map(|(group, &len)| {
            let raw = sizes[group.clone()]
                .iter()
                .try_fold(0u64, |sum, size| sum.checked_add(size.raw))
                .ok_or(BackendError::Table("a stream size overflows"))?;
            if len > raw {
                return Err(BackendError::Table("impossible stream sizes"));
            }
            Ok(Stream {
                columns: group.clone(),
                raw,
                payload: take(&mut section, len, "a payload is cut off")?,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if method == Method::ZstdGrouped {
        sizes = share_streams_by_raw_length(sizes, &groups, &stored);
    }
    Ok(Section {
        method,
        sizes,
        streams,
    })
}

fn read_entries(rest: &mut &[u8], with_payloads: bool) -> Result<Vec<ColumnSize>, BackendError> {
    let count = take_varint(rest)?;
    let smallest_entry_bytes = if with_payloads { 5 } else { 4 };
    if count > rest.len() as u64 / smallest_entry_bytes {
        return Err(BackendError::Table("more columns than the table can hold"));
    }
    let mut previous: Option<ColumnKey> = None;
    (0..count)
        .map(|_| {
            let &[layer, coding] = take(rest, 2, "an entry is cut off")? else {
                return Err(BackendError::Table("an entry is cut off"));
            };
            let layer = Layer::from_code(layer).ok_or(BackendError::Table("unknown layer"))?;
            let coding = Coding::from_code(coding).ok_or(BackendError::Table("unknown coding"))?;
            let id = take_varint(rest)?
                .checked_add(id_base(previous, layer))
                .ok_or(BackendError::Table("a column id overflows"))?;
            let key = ColumnKey::new(layer, id);
            if previous.is_some_and(|previous| previous >= key) {
                return Err(BackendError::Table("columns out of order"));
            }
            previous = Some(key);
            let items = take_varint(rest)?;
            let raw = match coding.width() {
                Some(width) => items.checked_mul(width),
                None => Some(take_varint(rest)?),
            }
            .ok_or(BackendError::Table("a column size overflows"))?;
            let coded = if with_payloads { take_varint(rest)? } else { 0 };
            if items == 0 || raw < items || coded > raw {
                return Err(BackendError::Table("impossible column sizes"));
            }
            Ok(ColumnSize {
                key,
                coding,
                items,
                raw,
                coded,
            })
        })
        .collect()
}

pub fn inspect(method: Method, section: &[u8]) -> Result<Vec<ColumnSize>, BackendError> {
    read_section(method, section).map(|section| section.sizes)
}

pub fn decode(method: Method, section: &[u8]) -> Result<ColumnStore, BackendError> {
    let Section {
        method,
        sizes,
        streams,
    } = read_section(method, section)?;
    let columns: Vec<Vec<Stored>> = streams
        .par_iter()
        .map(|stream| decode_stream(method, &sizes[stream.columns.clone()], stream))
        .collect::<Result<_, _>>()?;
    Ok(sizes
        .iter()
        .map(|size| size.key)
        .zip(columns.into_iter().flatten())
        .collect())
}

fn decode_stream(
    method: Method,
    sizes: &[ColumnSize],
    stream: &Stream<'_>,
) -> Result<Vec<Stored>, BackendError> {
    let damaged = |key: ColumnKey| move |problem| BackendError::Column { key, problem };
    let first = sizes
        .first()
        .ok_or(BackendError::Table("a stream with no column"))?;
    let raw: Cow<'_, [u8]> = if stream.payload.len() as u64 == stream.raw {
        Cow::Borrowed(stream.payload)
    } else {
        Cow::Owned(decompress(method, stream.payload, stream.raw).map_err(damaged(first.key))?)
    };
    if let [only] = sizes {
        return Ok(vec![to_stored(only, raw).map_err(damaged(only.key))?]);
    }
    let mut rest = &raw[..];
    sizes
        .iter()
        .map(|size| {
            let bytes = take(&mut rest, size.raw, "a stream is shorter than its columns")?;
            to_stored(size, Cow::Borrowed(bytes)).map_err(damaged(size.key))
        })
        .collect()
}

fn to_stored(size: &ColumnSize, raw: Cow<'_, [u8]>) -> Result<Stored, &'static str> {
    let Some(layout) = size.coding.layout() else {
        return Ok(Stored::Bytes(raw.into_owned()));
    };
    let ints = IntBytes::from_bytes(layout, raw.into_owned())
        .ok_or("its integers are not well-formed varints")?;
    if ints.len() as u64 == size.items {
        Ok(Stored::Ints(ints))
    } else {
        Err("it does not hold the recorded number of integers")
    }
}

fn compress(encoder: Encoder, raw: &[u8]) -> io::Result<Vec<u8>> {
    let len = raw.len() as u64;
    match encoder {
        Encoder::LzmaExtreme => lzma(raw, &xz_9e_options(len)),
        Encoder::Lzma6 => {
            xz_native::compress_raw(raw, &xz_6_options(len)?).map_err(io::Error::other)
        }
        Encoder::Zstd9Grouped => zstd(raw),
    }
}

fn decompress(method: Method, payload: &[u8], raw_len: u64) -> Result<Vec<u8>, &'static str> {
    let reserve = usize::try_from(raw_len).map_err(|_| "it is larger than memory")?;
    let mut raw = Vec::new();
    raw.try_reserve_exact(reserve)
        .map_err(|_| "not enough memory for it")?;
    match method {
        Method::Lzma => unlzma(payload, raw_len, &mut raw),
        Method::ZstdGrouped => unzstd(payload, &mut raw),
    }
    .map_err(|_| "its compressed data is damaged")?;
    if raw.len() as u64 == raw_len {
        Ok(raw)
    } else {
        Err("it does not have its recorded length")
    }
}

fn lzma_dictionary_size(len: u64) -> u32 {
    len.next_power_of_two()
        .clamp(LZMA_MIN_DICTIONARY, XZ_9_DICTIONARY) as u32
}

fn xz_9e_options(len: u64) -> LzmaOptions {
    let mut options = LzmaOptions::with_preset(9);
    options.dict_size = lzma_dictionary_size(len);
    options.nice_len = 273;
    options.depth_limit = 512;
    options
}

fn xz_options(preset: u32, method: RawMethod) -> io::Result<RawOptions> {
    RawOptions::preset(method, preset).map_err(io::Error::other)
}

fn xz_6_options(len: u64) -> io::Result<RawOptions> {
    let mut options = xz_options(6, RawMethod::lzma1_ext(None, false))?;
    options.lzma.dict_size =
        len.next_power_of_two()
            .clamp(LZMA_MIN_DICTIONARY, u64::from(options.lzma.dict_size)) as u32;
    Ok(options)
}

fn lzma(raw: &[u8], options: &LzmaOptions) -> io::Result<Vec<u8>> {
    let mut writer = LzmaWriter::new_no_header(Vec::new(), options, false)?;
    writer.write_all(raw)?;
    writer.finish()
}

fn unlzma(payload: &[u8], raw_len: u64, raw: &mut Vec<u8>) -> io::Result<()> {
    let damaged = || io::Error::from(io::ErrorKind::InvalidData);
    let mut options = xz_options(9, RawMethod::lzma1_ext(Some(raw_len), true))?;
    options.lzma.dict_size = lzma_dictionary_size(raw_len);
    let mut decoder = RawDecoder::with_options(&options).map_err(io::Error::other)?;
    raw.resize(usize::try_from(raw_len).map_err(|_| damaged())?, 0);
    let (mut read, mut written) = (0, 0);
    loop {
        let (r, w, status) = decoder
            .decode(
                payload.get(read..).ok_or_else(damaged)?,
                raw.get_mut(written..).ok_or_else(damaged)?,
                true,
            )
            .map_err(io::Error::other)?;
        (read, written) = (read + r, written + w);
        match status {
            Status::StreamEnd if read == payload.len() => break,
            Status::StreamEnd => return Err(damaged()),
            _ if r == 0 && w == 0 => return Err(damaged()),
            _ => {}
        }
    }
    raw.truncate(written);
    Ok(())
}

fn zstd_window_log(len: usize) -> u32 {
    len.max(1)
        .next_power_of_two()
        .trailing_zeros()
        .clamp(ZSTD_MIN_WINDOW_LOG, ZSTD_DECODER_DEFAULT_MAX_WINDOW_LOG)
}

fn zstd(raw: &[u8]) -> io::Result<Vec<u8>> {
    let mut compressor = zstd::bulk::Compressor::new(ZSTD_LEVEL)?;
    for parameter in [
        CParameter::ContentSizeFlag(false),
        CParameter::ChecksumFlag(false),
        CParameter::DictIdFlag(false),
        CParameter::WindowLog(zstd_window_log(raw.len())),
    ] {
        compressor.set_parameter(parameter)?;
    }
    compressor.compress(raw)
}

fn unzstd(payload: &[u8], raw: &mut Vec<u8>) -> io::Result<()> {
    let mut decompressor = zstd::bulk::Decompressor::new()?;
    decompressor.set_parameter(DParameter::WindowLogMax(
        ZSTD_DECODER_DEFAULT_MAX_WINDOW_LOG,
    ))?;
    decompressor.decompress_to_buffer(payload, raw).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::columns::{Column, Columns};

    const TEXT: ColumnKey = ColumnKey::new(Layer::Raw, 0);
    const TINY: ColumnKey = ColumnKey::new(Layer::Container, 0);
    const EMPTY: ColumnKey = ColumnKey::new(Layer::Container, 3);
    const SMALL_INTS: ColumnKey = ColumnKey::new(Layer::Entity, 77);
    const WIDE_INTS: ColumnKey = ColumnKey::new(Layer::Entity, 1 << 40);
    const NOISY_INTS: ColumnKey = ColumnKey::new(Layer::Message, 9);

    const ENCODERS: [Encoder; 3] = [Encoder::LzmaExtreme, Encoder::Lzma6, Encoder::Zstd9Grouped];

    fn sample() -> ColumnStore {
        let mut columns = ColumnStore::default();
        let text: Vec<u8> = b"the same line again and again\n".repeat(200);
        columns.push_bytes(TEXT, &text).unwrap();
        columns.push_bytes(TINY, b"tiny").unwrap();
        columns.push_bytes(EMPTY, b"").unwrap();
        for i in 0..5000u64 {
            let value = if i % 500 == 0 { u64::MAX - i } else { i % 3 };
            columns.push_int(SMALL_INTS, value).unwrap();
        }
        let mut noise = 12345u64;
        for _ in 0..5000 {
            noise = noise
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            columns.push_int(WIDE_INTS, noise >> 48).unwrap();
            columns.push_int(NOISY_INTS, noise >> 40).unwrap();
        }
        columns
    }

    fn small_sample() -> ColumnStore {
        let mut columns = ColumnStore::default();
        columns.push_bytes(TEXT, &b"again and ".repeat(30)).unwrap();
        columns.push_bytes(TINY, b"tiny").unwrap();
        for i in 0..300u64 {
            columns.push_int(SMALL_INTS, i % 3).unwrap();
            columns.push_int(WIDE_INTS, 0xc000_0000 + i * i).unwrap();
        }
        columns
    }

    fn decoded(method: Method, section: &[u8]) -> Columns {
        Columns::from(&decode(method, section).unwrap())
    }

    fn encoded(columns: &ColumnStore, encoder: Encoder) -> (Vec<u8>, Vec<ColumnSize>) {
        let mut section = b"before".to_vec();
        let sizes = encode(columns, encoder, &mut section).unwrap();
        assert!(section.starts_with(b"before"));
        (section.split_off(6), sizes)
    }

    #[test]
    fn columns_round_trip_and_empty_ones_are_dropped() {
        let columns = sample();
        let (section, sizes) = encoded(&columns, Encoder::LzmaExtreme);
        assert_eq!(inspect(Method::Lzma, &section).unwrap(), sizes);
        let keys: Vec<_> = sizes.iter().map(|size| size.key).collect();
        assert_eq!(keys, [TINY, TEXT, NOISY_INTS, SMALL_INTS, WIDE_INTS]);
        let size = |key| sizes.iter().find(|size| size.key == key).unwrap();
        assert_eq!((size(TINY).raw, size(TINY).coded), (4, 4));
        assert!(size(TEXT).coded < 100 && size(TEXT).raw == 6000);
        assert_eq!(size(TEXT).coding, Coding::Bytes);
        assert_eq!(size(SMALL_INTS).coding, Coding::Varint);
        assert_eq!(size(WIDE_INTS).coding, Coding::Fixed2);
        assert_eq!(
            (size(WIDE_INTS).raw, size(WIDE_INTS).coded),
            (10_000, 10_000)
        );
        assert_eq!(size(NOISY_INTS).coding, Coding::Fixed4);
        for (key, column) in columns.iter() {
            let Stored::Ints(ints) = column else { continue };
            let fixed = Coding::fixed_for(ints.iter().max().unwrap());
            for coding in [Coding::Varint, fixed] {
                let raw = ints_to_bytes(ints.iter(), coding);
                let other = compress(Encoder::LzmaExtreme, &raw)
                    .unwrap()
                    .len()
                    .min(raw.len());
                assert!(size(*key).coded <= other as u64, "{key:?} {coding:?}");
            }
        }
        assert_eq!(size(SMALL_INTS).items, 5000);

        let mut expected = Columns::from(&columns);
        expected.0.retain(|_, column| !column.is_empty());
        assert_eq!(decoded(Method::Lzma, &section), expected);
    }

    #[test]
    fn every_encoder_round_trips_with_its_method() {
        let columns = sample();
        let mut expected = Columns::from(&columns);
        expected.0.retain(|_, column| !column.is_empty());
        let per_column = encoded(&columns, Encoder::LzmaExtreme).1;
        for encoder in ENCODERS {
            let (section, sizes) = encoded(&columns, encoder);
            let method = encoder.method();
            assert_eq!(inspect(method, &section).unwrap(), sizes, "{encoder:?}");
            assert_eq!(decoded(method, &section), expected, "{encoder:?}");
            let codings = |sizes: &[ColumnSize]| -> Vec<Coding> {
                sizes.iter().map(|size| size.coding).collect()
            };
            assert_eq!(codings(&sizes), codings(&per_column), "{encoder:?}");
            let payloads: u64 = sizes.iter().map(|size| size.coded).sum();
            assert!(section.len() as u64 > payloads);
        }
    }

    #[test]
    fn xz_6_streams_decode_with_the_xz_9_stream_settings() {
        let (six, nine) = (
            xz_6_options(u64::MAX).unwrap().lzma,
            LzmaOptions::with_preset(9),
        );
        assert_eq!((six.lc, six.lp, six.pb), (nine.lc, nine.lp, nine.pb));
        assert!(u64::from(six.dict_size) <= XZ_9_DICTIONARY);
    }

    #[test]
    fn grouped_streams_follow_layers_and_size() {
        let size = |layer, id, raw| ColumnSize {
            key: ColumnKey::new(layer, id),
            coding: Coding::Bytes,
            items: raw,
            raw,
            coded: 0,
        };
        let half = MAX_GROUP_RAW_BYTES / 2;
        let sizes = [
            size(Layer::Container, 0, 10),
            size(Layer::Container, 1, 20),
            size(Layer::Message, 0, half),
            size(Layer::Message, 1, half),
            size(Layer::Message, 2, 1),
            size(Layer::Entity, 0, 3 * MAX_GROUP_RAW_BYTES),
            size(Layer::Entity, 1, 5),
            size(Layer::Entity, 2, 7),
        ];
        assert_eq!(groups_of(&sizes), [0..2, 2..4, 4..5, 5..6, 6..8]);
        assert_eq!(groups_of(&[]), []);
        let stored = [25, half, 1, MAX_GROUP_RAW_BYTES, 3];
        let shared = share_streams_by_raw_length(sizes.to_vec(), &groups_of(&sizes), &stored);
        let coded: Vec<u64> = shared.iter().map(|size| size.coded).collect();
        assert_eq!(
            coded,
            [8, 17, half / 2, half / 2, 1, MAX_GROUP_RAW_BYTES, 1, 2],
            "{coded:?}"
        );
    }

    #[test]
    fn grouped_streams_round_trip_past_the_group_size() {
        let big = |seed: u8| -> Vec<u8> {
            (0..MAX_GROUP_RAW_BYTES as usize / 2 + 1000)
                .map(|i| (i as u8).wrapping_mul(seed) ^ (i >> 9) as u8)
                .collect()
        };
        let mut columns = ColumnStore::default();
        columns
            .push_bytes(ColumnKey::new(Layer::Raw, 1), &big(3))
            .unwrap();
        columns
            .push_bytes(ColumnKey::new(Layer::Raw, 2), &big(5))
            .unwrap();
        columns
            .push_bytes(ColumnKey::new(Layer::Raw, 3), b"short")
            .unwrap();
        let (section, sizes) = encoded(&columns, Encoder::Zstd9Grouped);
        assert_eq!(groups_of(&sizes), [0..1, 1..3]);
        assert_eq!(
            decoded(Method::ZstdGrouped, &section),
            Columns::from(&columns)
        );
    }

    #[test]
    fn every_fixed_width_round_trips() {
        for (largest, coding) in [
            (0u64, Coding::Fixed1),
            (0xff, Coding::Fixed1),
            (0x100, Coding::Fixed2),
            (0xffff, Coding::Fixed2),
            (0x1_0000, Coding::Fixed4),
            (0xffff_ffff, Coding::Fixed4),
            (0x1_0000_0000, Coding::Fixed8),
            (u64::MAX, Coding::Fixed8),
        ] {
            assert_eq!(Coding::fixed_for(largest), coding);
            let ints = vec![largest, 0, largest / 3, 1, largest];
            let size = ColumnSize {
                key: TEXT,
                coding,
                items: ints.len() as u64,
                raw: ints.len() as u64 * coding.width().unwrap(),
                coded: ints.len() as u64 * coding.width().unwrap(),
            };
            let bytes = ints_to_bytes(ints.iter().copied(), coding);
            let column = to_stored(&size, Cow::Borrowed(&bytes)).unwrap();
            assert_eq!(Column::from(&column), Column::Ints(ints));
        }
        for coding in Coding::ALL {
            assert_eq!(Coding::from_code(coding.code()), Some(coding));
        }
        assert_eq!(Coding::from_code(6), None);
        for method in Method::ALL {
            assert_eq!(Method::from_code(method.code()), Some(method));
        }
        assert_eq!(Method::from_code(2), None);
    }

    #[test]
    fn many_small_columns_cost_little_each() {
        let mut columns = ColumnStore::default();
        for id in 0..3000u64 {
            let key = ColumnKey::new(Layer::Entity, id * 7919);
            for i in 0..20 {
                columns.push_int(key, (id + i) % 5).unwrap();
            }
        }
        for encoder in ENCODERS {
            let (section, sizes) = encoded(&columns, encoder);
            let payload: u64 = sizes.iter().map(|size| size.coded).sum();
            let overhead = section.len() as u64 - payload;
            assert!(overhead < 6000, "{overhead} bytes for 3000 columns");
            assert_eq!(decoded(encoder.method(), &section), Columns::from(&columns));
        }
    }

    #[test]
    fn output_is_the_same_on_one_thread_and_on_many() {
        let columns = sample();
        for encoder in ENCODERS {
            let on = |threads: usize| {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap()
                    .install(|| encoded(&columns, encoder))
            };
            assert_eq!(on(1), on(4), "{encoder:?}");
        }
    }

    #[test]
    fn damaged_sections_never_decode_to_other_columns() {
        let columns = small_sample();
        let expected = Columns::from(&columns);
        for encoder in ENCODERS {
            let (section, _) = encoded(&columns, encoder);
            let mut refused = 0;
            for i in 0..section.len() {
                let mut bad = section.clone();
                bad[i] ^= 0x04;
                refused += usize::from(decode(encoder.method(), &bad).is_err());
            }
            assert!(
                refused > 30,
                "{encoder:?}: {refused} of {} refused",
                section.len()
            );
            for cut in 0..section.len() {
                assert!(
                    decode(encoder.method(), &section[..cut]).is_err(),
                    "{encoder:?}: cut at {cut}"
                );
            }
            let mut longer = section.clone();
            longer.push(0);
            assert!(decode(encoder.method(), &longer).is_err());
            assert_eq!(decoded(encoder.method(), &section), expected);
        }
    }

    #[test]
    fn impossible_tables_are_refused() {
        let table = |entries: &[&[u8]]| {
            let mut table = vec![entries.len() as u8];
            entries
                .iter()
                .for_each(|entry| table.extend_from_slice(entry));
            let mut section = vec![table.len() as u8, table.len() as u8];
            section.extend_from_slice(&table);
            section
        };
        let mut good = table(&[&[0, 0, 5, 2, 2], &[0, 0, 1, 1, 1]]);
        good.extend_from_slice(b"abc");
        let columns = decode(Method::Lzma, &good).unwrap();
        assert_eq!(
            columns.get(&ColumnKey::new(Layer::Container, 6)),
            Some(&Stored::Bytes(b"c".to_vec()))
        );
        for (problem, bad, payload) in [
            ("unknown layer", table(&[&[9, 0, 5, 2, 2]]), &b"ab"[..]),
            ("unknown coding", table(&[&[0, 9, 5, 2, 2]]), b"ab"),
            ("empty column", table(&[&[0, 0, 5, 0, 0]]), b""),
            (
                "payload longer than raw",
                table(&[&[0, 0, 5, 2, 3]]),
                b"abc",
            ),
            (
                "same key twice",
                table(&[&[0, 0, 5, 2, 2], &[0, 0, 0, 1, 1]]),
                b"abc",
            ),
            (
                "layers out of order",
                table(&[&[1, 0, 5, 2, 2], &[0, 0, 0, 1, 1]]),
                b"abc",
            ),
            ("payload missing", table(&[&[0, 0, 5, 2, 2]]), b"a"),
            ("bytes left over", table(&[&[0, 0, 5, 2, 2]]), b"abc"),
            (
                "2 items of 2 bytes in 3",
                table(&[&[0, 3, 5, 2, 3]]),
                b"abc",
            ),
            (
                "varint cut off",
                table(&[&[0, 1, 5, 1, 2, 2]]),
                &[0x81, 0x80],
            ),
            (
                "3 varints in 2 bytes",
                table(&[&[0, 1, 5, 3, 2, 2]]),
                &[1, 2],
            ),
            ("table shorter than stated", vec![200, 1, 0], b""),
            ("nothing at all", vec![], b""),
        ] {
            let mut section = bad;
            section.extend_from_slice(payload);
            assert!(
                decode(Method::Lzma, &section).is_err(),
                "{problem}: {section:?}"
            );
        }
    }

    #[test]
    fn dictionary_and_window_fit_the_input() {
        assert_eq!(lzma_dictionary_size(0), 4096);
        assert_eq!(lzma_dictionary_size(5000), 8192);
        assert_eq!(lzma_dictionary_size(64 << 20), 64 << 20);
        assert_eq!(lzma_dictionary_size(700 << 20), 64 << 20);
        assert_eq!(xz_6_options(5000).unwrap().lzma.dict_size, 8192);
        assert_eq!(xz_6_options(700 << 20).unwrap().lzma.dict_size, 8 << 20);
        assert_eq!(zstd_window_log(0), 10);
        assert_eq!(zstd_window_log(5000), 13);
        assert_eq!(zstd_window_log(32 << 20), 25);
        assert_eq!(zstd_window_log(700 << 20), 27);
    }
}
