use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rayon::ThreadPool;
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::backend::{self, BackendError, ColumnSize, Encoder, Method};
use crate::codec::{self, CodecFactory, FrameCodec, Level, RawCodec};
use crate::columns::{ColumnKey, ColumnReader, ColumnStore, Columns, JoinError, Layer, SplitError};
use crate::container::{self, Command};
use crate::format::{self, CONTAINER_VERSION, Codec, KnownCodec, Stage, Tag};
use crate::snappy::{self, Storage, Unwrapped};
use crate::varint;

pub const MAGIC: &[u8; 8] = b"REMCODER";
pub const WRITTEN_BY: &str = env!("CARGO_PKG_VERSION");

const FRAMES_PER_PARALLEL_BATCH: usize = 4096;

const VERIFIED: u8 = 1;
const NOT_VERIFIED: u8 = 2;

const SPLIT_BY_CODEC: u64 = 0;
const STORED_RAW: u64 = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Profile {
    Light,
    #[default]
    Balanced,
    Max,
}

impl Profile {
    pub const ALL: [Profile; 3] = [Profile::Light, Profile::Balanced, Profile::Max];

    pub const fn code(self) -> u8 {
        match self {
            Profile::Light => 0b001,
            Profile::Balanced => 0b010,
            Profile::Max => 0b100,
        }
    }

    pub fn from_code(code: u8) -> Option<Profile> {
        Profile::ALL
            .into_iter()
            .find(|profile| profile.code() == code)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Profile::Light => "light",
            Profile::Balanced => "balanced",
            Profile::Max => "max",
        }
    }

    pub const fn encoder(self) -> Encoder {
        match self {
            Profile::Light => Encoder::Zstd9Grouped,
            Profile::Balanced => Encoder::Lzma6,
            Profile::Max => Encoder::LzmaExtreme,
        }
    }
}

#[derive(Debug, Error)]
pub enum Unknown {
    #[error("container version {0}")]
    ContainerVersion(u8),
    #[error("required section {0}")]
    Section(u8),
    #[error("stage {0}")]
    Stage(u8),
    #[error("{0}")]
    Codec(Codec),
}

#[derive(Debug, Error)]
pub enum UnpackError {
    #[error("not a remcoder archive")]
    NotAnArchive,
    #[error("the archive is cut off")]
    CutOff,
    #[error("the archive is damaged: this version of remcoder does not know its {0}")]
    Unknown(Unknown),
    #[error(
        "the archive was written by remcoder {written_by}, this is {WRITTEN_BY}: upgrade to read it; \
         this version does not know its {unknown}"
    )]
    Newer {
        written_by: String,
        unknown: Unknown,
    },
    #[error("the archive is damaged: it does not begin with the writer section")]
    NoWriterFirst,
    #[error("the archive is damaged: the version that wrote it is not readable")]
    WrittenBy,
    #[error("the archive is damaged: its {} section is out of place", .0.name())]
    OutOfPlace(Tag),
    #[error("the archive is damaged: its {} section is missing", .0.name())]
    Missing(Tag),
    #[error("the archive is damaged: its {} section is malformed", .0.name())]
    Malformed(Tag),
    #[error("the archive is damaged: its codecs do not go together")]
    CodecsDoNotFit,
    #[error("the archive is damaged: unknown profile {0}")]
    UnknownProfile(u8),
    #[error("the archive is damaged: unknown verified flag {0}")]
    UnknownVerified(u8),
    #[error(
        "the archive is damaged: profile {} does not go with compression method {}",
        .profile.name(),
        .method.name()
    )]
    ProfileAndMethod { profile: Profile, method: Method },
    #[error("the archive was packed at level {}, which this build cannot read", .0.name())]
    NoCodec(Level),
    #[error("the archive is damaged: {0}")]
    Columns(#[from] BackendError),
    #[error("the archive is damaged: {0}")]
    Join(#[from] JoinError),
    #[error("not enough memory to restore a file of {0} bytes")]
    OutOfMemory(u64),
    #[error(
        "restored {restored} bytes but the original had {original}; refusing to write a wrong file"
    )]
    WrongSize { restored: u64, original: u64 },
    #[error(
        "the restored file has SHA-256 {restored} but the original had {original}; \
         refusing to write a wrong file"
    )]
    WrongHash { restored: String, original: String },
}

#[derive(Debug, Error)]
pub enum LevelError {
    #[error("this build has no codec for it")]
    NoCodec,
    #[error("splitting failed: {0}")]
    Split(#[from] SplitError),
    #[error("coding the columns failed: {0}")]
    Backend(#[from] BackendError),
    #[error("the archive did not restore: {0}")]
    DoesNotRestore(#[from] UnpackError),
    #[error("the archive restored to different bytes")]
    RestoresDifferently,
}

#[derive(Debug, Error)]
pub enum PackError {
    #[error("no level produced an archive that restores: {}", describe(.0))]
    NothingRestores(Vec<SteppedDown>),
}

#[derive(Debug)]
pub struct SteppedDown {
    pub level: Level,
    pub reason: LevelError,
}

fn describe(stepped_down: &[SteppedDown]) -> String {
    stepped_down
        .iter()
        .map(|step| format!("level {}: {}", step.level.name(), step.reason))
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn column_name(key: ColumnKey) -> String {
    let known = [
        (container::column::HEADER, "file header"),
        (container::column::COMMANDS, "frame commands"),
        (container::column::TICK_DELTAS, "frame ticks"),
        (container::column::TAIL, "opaque tail"),
        (container::column::FALLBACK, "codec fallback flags"),
        (snappy::column::STORAGE, "snappy storage flags"),
        (snappy::column::PREAMBLES, "snappy preambles"),
        (snappy::column::TAGS, "snappy tags"),
        (snappy::column::OFFSETS, "snappy offsets"),
        (snappy::column::KEPT_RAW, "snappy frames kept raw"),
        (snappy::column::KEPT_RAW_LEN, "snappy kept raw lengths"),
        (codec::column::BODIES, "frame bodies"),
        (codec::column::LENGTHS, "frame body lengths"),
    ];
    known
        .iter()
        .find(|(known, _)| *known == key)
        .map(|(_, name)| (*name).to_string())
        .or_else(|| crate::messages::column_name(key))
        .unwrap_or_else(|| format!("{} column {}", key.layer.name(), key.id))
}

const SNAPPY_SIDE_INFO_COLUMNS: [ColumnKey; 4] = [
    snappy::column::STORAGE,
    snappy::column::PREAMBLES,
    snappy::column::TAGS,
    snappy::column::OFFSETS,
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub frames: u64,
    pub snappy_frames: u64,
    pub snappy_recompressed: u64,
    pub snappy_side_info: u64,
    pub snappy_kept_raw: u64,
    pub codec_fallbacks: u64,
    pub first_fallback: Option<String>,
}

#[derive(Debug)]
pub struct Report {
    pub original: u64,
    pub archive: u64,
    pub sha256: [u8; 32],
    pub profile: Profile,
    pub verified: bool,
    pub requested: Level,
    pub level: Level,
    pub codecs: Vec<KnownCodec>,
    pub stepped_down: Vec<SteppedDown>,
    pub columns: Vec<ColumnSize>,
    pub names: BTreeMap<ColumnKey, String>,
    pub counts: Counts,
    pub pack_time: Duration,
    pub verify_time: Duration,
}

impl Report {
    pub fn column_name(&self, key: ColumnKey) -> String {
        self.names
            .get(&key)
            .cloned()
            .unwrap_or_else(|| column_name(key))
    }

    fn sum(&self, wanted: impl Fn(&ColumnSize) -> bool) -> (u64, u64) {
        self.columns
            .iter()
            .filter(|column| wanted(column))
            .fold((0, 0), |(raw, coded), column| {
                (raw + column.raw, coded + column.coded)
            })
    }

    pub fn column(&self, key: ColumnKey) -> (u64, u64) {
        self.sum(|column| column.key == key)
    }

    pub fn layer(&self, layer: Layer) -> (u64, u64) {
        self.sum(|column| column.key.layer == layer)
    }

    pub fn snappy_side(&self) -> (u64, u64) {
        self.sum(|column| SNAPPY_SIDE_INFO_COLUMNS.contains(&column.key))
    }

    pub fn overhead(&self) -> u64 {
        self.archive - self.sum(|_| true).1
    }

    pub fn tail(&self) -> u64 {
        self.column(container::column::TAIL).0
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn percent(n: u64, of: u64) -> f64 {
    if of == 0 {
        0.0
    } else {
        100.0 * n as f64 / of as f64
    }
}

const LAYERS_SUMMED_IN_TEXT_REPORT: [Layer; 2] = [Layer::Message, Layer::Entity];

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "original  {:>12} bytes  sha256 {}",
            self.original,
            hex(&self.sha256)
        )?;
        writeln!(
            f,
            "archive   {:>12} bytes  {:.2}% of original",
            self.archive,
            percent(self.archive, self.original)
        )?;
        writeln!(f, "level     {}", self.level.name())?;
        writeln!(f, "profile   {}", self.profile.name())?;
        for step in &self.stepped_down {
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
                percent(coded, self.archive)
            )
        };
        for column in &self.columns {
            if !LAYERS_SUMMED_IN_TEXT_REPORT.contains(&column.key.layer) {
                line(
                    &self.column_name(column.key),
                    Some(column.raw),
                    column.coded,
                )?;
            }
        }
        for layer in LAYERS_SUMMED_IN_TEXT_REPORT {
            let count = self.columns.iter().filter(|c| c.key.layer == layer).count();
            if count > 0 {
                let (raw, coded) = self.layer(layer);
                line(
                    &format!("{} layer ({count} columns)", layer.name()),
                    Some(raw),
                    coded,
                )?;
            }
        }
        line("archive header", None, self.overhead())?;
        let (raw, coded) = self.snappy_side();
        line("snappy side info (sum)", Some(raw), coded)?;
        writeln!(f)?;
        let counts = &self.counts;
        writeln!(
            f,
            "frames {}, of which snappy {}: recompressed exactly {}, rebuilt from side information {}, kept raw {}",
            counts.frames,
            counts.snappy_frames,
            counts.snappy_recompressed,
            counts.snappy_side_info,
            counts.snappy_kept_raw
        )?;
        if self.tail() > 0 {
            writeln!(
                f,
                "NOT UNDERSTOOD: {} bytes ({:.2}% of the file) are not complete frames and are stored as opaque tail",
                self.tail(),
                percent(self.tail(), self.original)
            )?;
        }
        if counts.snappy_kept_raw > 0 {
            writeln!(
                f,
                "NOT UNDERSTOOD: {} snappy frames ({} bytes) could not be taken apart and are stored compressed",
                counts.snappy_kept_raw,
                self.column(snappy::column::KEPT_RAW).0
            )?;
        }
        if counts.codec_fallbacks > 0 {
            writeln!(
                f,
                "NOT UNDERSTOOD: {} frame bodies were refused by the {} codec and are stored raw; the first: {}",
                counts.codec_fallbacks,
                self.level.name(),
                counts
                    .first_fallback
                    .as_deref()
                    .unwrap_or("no reason given")
            )?;
        }
        if self.verified {
            write!(
                f,
                "pack {:.1} s, verify {:.1} s",
                self.pack_time.as_secs_f64(),
                self.verify_time.as_secs_f64()
            )
        } else {
            write!(
                f,
                "pack {:.1} s, NOT VERIFIED: run verify on the archive before trusting it",
                self.pack_time.as_secs_f64()
            )
        }
    }
}

fn write_into(
    store: &mut ColumnStore,
    write: impl FnOnce(&mut Columns) -> Result<(), SplitError>,
) -> Result<(), SplitError> {
    let mut written = Columns::default();
    write(&mut written)?;
    store.append(written)
}

fn split(
    file: &[u8],
    level: Level,
    codec: &mut dyn FrameCodec,
) -> Result<(ColumnStore, Counts), SplitError> {
    let walk = container::walk(file);
    let mut columns = ColumnStore::default();
    let mut counts = Counts {
        frames: walk.frames.len() as u64,
        ..Counts::default()
    };
    columns.push_bytes(container::column::HEADER, walk.header)?;
    let mut previous_tick = 0u32;
    for frames in walk.frames.chunks(FRAMES_PER_PARALLEL_BATCH) {
        let unwrapped: Vec<Option<Unwrapped<'_>>> = frames
            .par_iter()
            .map(|frame| {
                frame
                    .command
                    .is_snappy()
                    .then(|| snappy::unwrap(frame.body))
            })
            .collect();
        for (frame, unwrapped) in frames.iter().zip(unwrapped) {
            columns.push_int(container::column::COMMANDS, u64::from(frame.command.0))?;
            columns.push_int(
                container::column::TICK_DELTAS,
                u64::from(frame.tick.wrapping_sub(previous_tick)),
            )?;
            previous_tick = frame.tick;
            if let Some(unwrapped) = &unwrapped {
                counts.snappy_frames += 1;
                columns.push_int(snappy::column::STORAGE, unwrapped.storage().code())?;
            }
            let body: Cow<'_, [u8]> = match unwrapped {
                None => Cow::Borrowed(frame.body),
                Some(Unwrapped::Recompressed(raw)) => {
                    counts.snappy_recompressed += 1;
                    Cow::Owned(raw)
                }
                Some(Unwrapped::SideInfo(raw, side)) => {
                    counts.snappy_side_info += 1;
                    write_into(&mut columns, |out| side.write(out))?;
                    Cow::Owned(raw)
                }
                Some(Unwrapped::KeptRaw(body)) => {
                    counts.snappy_kept_raw += 1;
                    columns.push_int(snappy::column::KEPT_RAW_LEN, body.len() as u64)?;
                    columns.push_bytes(snappy::column::KEPT_RAW, body)?;
                    continue;
                }
            };
            let (kind, tick) = (frame.command.kind(), frame.tick);
            if level == Level::Raw {
                write_into(&mut columns, |out| RawCodec.split(kind, tick, &body, out))?;
                continue;
            }
            let mut columns_kept_if_split = Columns::default();
            match codec.split(kind, tick, &body, &mut columns_kept_if_split) {
                Ok(()) => {
                    columns.push_int(container::column::FALLBACK, SPLIT_BY_CODEC)?;
                    columns.append(columns_kept_if_split)?;
                }
                Err(refusal) => {
                    counts.codec_fallbacks += 1;
                    counts
                        .first_fallback
                        .get_or_insert_with(|| refusal.to_string());
                    columns.push_int(container::column::FALLBACK, STORED_RAW)?;
                    write_into(&mut columns, |out| RawCodec.split(kind, tick, &body, out))?;
                }
            }
        }
    }
    if level != Level::Raw {
        codec.finish(&mut columns)?;
    }
    columns.push_bytes(container::column::TAIL, walk.tail)?;
    Ok((columns, counts))
}

struct Pending {
    command: Command,
    tick: u32,
    body: Body,
}

enum Body {
    AsInFile(Vec<u8>),
    ToRecompress(Vec<u8>),
}

fn join(
    columns: &ColumnStore,
    level: Level,
    codec: &mut dyn FrameCodec,
    size: u64,
) -> Result<Vec<u8>, UnpackError> {
    let invalid = |reason: &str| JoinError::invalid(Layer::Container, reason);
    let mut out = Vec::new();
    let reserve = usize::try_from(size).map_err(|_| UnpackError::OutOfMemory(size))?;
    out.try_reserve_exact(reserve)
        .map_err(|_| UnpackError::OutOfMemory(size))?;
    let mut reader = ColumnReader::stored(columns);
    out.extend_from_slice(reader.rest(container::column::HEADER)?);

    let mut tick = 0u32;
    let mut pending: Vec<Pending> = Vec::new();
    while !reader.is_at_end(container::column::COMMANDS) {
        let command = u32::try_from(reader.int(container::column::COMMANDS)?)
            .map(Command)
            .map_err(|_| invalid("a command above 32 bits"))?;
        let step = u32::try_from(reader.int(container::column::TICK_DELTAS)?)
            .map_err(|_| invalid("a tick step above 32 bits"))?;
        tick = tick.wrapping_add(step);

        let storage = if command.is_snappy() {
            let code = reader.int(snappy::column::STORAGE)?;
            Some(
                Storage::from_code(code)
                    .ok_or_else(|| JoinError::invalid(Layer::Snappy, "unknown storage flag"))?,
            )
        } else {
            None
        };
        let body = if storage == Some(Storage::KeptRaw) {
            let len = reader.count(snappy::column::KEPT_RAW_LEN)?;
            Body::AsInFile(reader.bytes(snappy::column::KEPT_RAW, len)?.to_vec())
        } else {
            let stored_raw = level == Level::Raw
                || match reader.int(container::column::FALLBACK)? {
                    SPLIT_BY_CODEC => false,
                    STORED_RAW => true,
                    _ => return Err(invalid("unknown codec fallback flag").into()),
                };
            let raw = if stored_raw {
                RawCodec.join(command.kind(), tick, &mut reader)?
            } else {
                codec.join(command.kind(), tick, &mut reader)?
            };
            match storage {
                None | Some(Storage::KeptRaw) => Body::AsInFile(raw),
                Some(Storage::SideInfo) => Body::AsInFile(snappy::rewrap(&raw, &mut reader)?),
                Some(Storage::Recompressed) => Body::ToRecompress(raw),
            }
        };
        pending.push(Pending {
            command,
            tick,
            body,
        });
        if pending.len() == FRAMES_PER_PARALLEL_BATCH {
            write_frames(&mut out, &pending);
            pending.clear();
        }
    }
    write_frames(&mut out, &pending);
    out.extend_from_slice(reader.rest(container::column::TAIL)?);
    reader.finish()?;
    Ok(out)
}

fn write_frames(out: &mut Vec<u8>, frames: &[Pending]) {
    let bodies: Vec<Cow<'_, [u8]>> = frames
        .par_iter()
        .map(|frame| match &frame.body {
            Body::AsInFile(body) => Cow::Borrowed(&body[..]),
            Body::ToRecompress(raw) => {
                let mut compressed = Vec::with_capacity(raw.len() / 2);
                snappy::compress(raw, &mut compressed);
                Cow::Owned(compressed)
            }
        })
        .collect();
    for (frame, body) in frames.iter().zip(&bodies) {
        container::write_frame(out, frame.command, frame.tick, body);
    }
}

#[derive(Clone, Copy)]
struct Made {
    level: Level,
    profile: Profile,
    verified: bool,
}

fn verified_code(verified: bool) -> u8 {
    if verified { VERIFIED } else { NOT_VERIFIED }
}

fn write_archive(original: &[u8], sha256: &[u8; 32], made: Made, columns: &[u8]) -> Vec<u8> {
    let mut facts = Vec::with_capacity(varint::len(original.len() as u64) + sha256.len());
    varint::write(&mut facts, original.len() as u64);
    facts.extend_from_slice(sha256);
    let codecs = format::recorded(made.level, made.profile.encoder().method());
    let mut out = Vec::with_capacity(columns.len() + 128);
    out.extend_from_slice(MAGIC);
    out.push(CONTAINER_VERSION);
    format::write_section(&mut out, Tag::Writer, WRITTEN_BY.as_bytes());
    format::write_section(&mut out, Tag::Original, &facts);
    format::write_section(
        &mut out,
        Tag::Made,
        &[made.profile.code(), verified_code(made.verified)],
    );
    format::write_section(&mut out, Tag::Codecs, &format::write_codecs(&codecs));
    format::write_section(&mut out, Tag::Columns, columns);
    out
}

struct Parsed<'a> {
    written_by: &'a str,
    made: Made,
    codecs: Vec<KnownCodec>,
    method: Method,
    size: u64,
    sha256: [u8; 32],
    columns: &'a [u8],
}

#[derive(Debug)]
pub struct Info {
    pub archive: u64,
    pub original: u64,
    pub sha256: [u8; 32],
    pub written_by: String,
    pub container_version: u8,
    pub codecs: Vec<KnownCodec>,
    pub level: Level,
    pub profile: Profile,
    pub verified: bool,
    pub columns: Vec<ColumnSize>,
}

fn take<'a>(rest: &mut &'a [u8], n: usize) -> Result<&'a [u8], UnpackError> {
    let (head, tail) = rest.split_at_checked(n).ok_or(UnpackError::CutOff)?;
    *rest = tail;
    Ok(head)
}

fn take_array<const N: usize>(rest: &mut &[u8]) -> Result<[u8; N], UnpackError> {
    take(rest, N)?.try_into().map_err(|_| UnpackError::CutOff)
}

fn written_by(payload: &[u8]) -> Result<&str, UnpackError> {
    std::str::from_utf8(payload)
        .ok()
        .filter(|version| format::is_readable_writer(version))
        .ok_or(UnpackError::WrittenBy)
}

fn first_section_as_writer<'a>(rest: &mut &'a [u8]) -> Result<&'a str, UnpackError> {
    let first = format::next_section(rest).ok_or(UnpackError::CutOff)?;
    if first.tag != Tag::Writer.code() {
        return Err(UnpackError::NoWriterFirst);
    }
    written_by(first.payload)
}

fn refusal(newer_writer: Option<&str>, unknown: Unknown) -> UnpackError {
    match newer_writer {
        Some(written_by) => UnpackError::Newer {
            written_by: written_by.to_owned(),
            unknown,
        },
        None => UnpackError::Unknown(unknown),
    }
}

fn original(payload: &[u8]) -> Result<(u64, [u8; 32]), UnpackError> {
    let malformed = || UnpackError::Malformed(Tag::Original);
    let mut rest = payload;
    let size = varint::take(&mut rest).ok_or_else(malformed)?;
    let sha256 = rest.try_into().map_err(|_| malformed())?;
    Ok((size, sha256))
}

fn made(payload: &[u8]) -> Result<(Profile, bool), UnpackError> {
    let &[profile, verified] = payload else {
        return Err(UnpackError::Malformed(Tag::Made));
    };
    let profile = Profile::from_code(profile).ok_or(UnpackError::UnknownProfile(profile))?;
    let verified = match verified {
        VERIFIED => true,
        NOT_VERIFIED => false,
        other => return Err(UnpackError::UnknownVerified(other)),
    };
    Ok((profile, verified))
}

fn codecs(
    payload: &[u8],
    refuse: impl Fn(Unknown) -> UnpackError,
) -> Result<(Vec<KnownCodec>, Level, Method), UnpackError> {
    let malformed = || UnpackError::Malformed(Tag::Codecs);
    let mut rest = payload;
    let mut known = Vec::with_capacity(Stage::ALL.len());
    while let Some((&stage, mut after)) = rest.split_first() {
        if known.len() == Stage::ALL.len() {
            return Err(malformed());
        }
        let stage = Stage::from_code(stage).ok_or_else(|| refuse(Unknown::Stage(stage)))?;
        let id = varint::take(&mut after).ok_or_else(malformed)?;
        let version = varint::take(&mut after).ok_or_else(malformed)?;
        rest = after;
        let codec = Codec { stage, id, version };
        known.push(format::known(codec).ok_or_else(|| refuse(Unknown::Codec(codec)))?);
    }
    let level = format::level_of(&known).ok_or(UnpackError::CodecsDoNotFit)?;
    let method = format::method_of(&known).ok_or(UnpackError::CodecsDoNotFit)?;
    if known != format::recorded(level, method) {
        return Err(UnpackError::CodecsDoNotFit);
    }
    Ok((known, level, method))
}

type Payloads<'a> = [Option<&'a [u8]>; Tag::IN_ORDER.len()];

fn sections_after_the_writer(
    mut rest: &[u8],
    refuse: impl Fn(Unknown) -> UnpackError,
) -> Result<Payloads<'_>, UnpackError> {
    let mut found: Payloads<'_> = [None; Tag::IN_ORDER.len()];
    let mut last = Tag::Writer;
    while !rest.is_empty() {
        let section = format::next_section(&mut rest).ok_or(UnpackError::CutOff)?;
        match Tag::from_code(section.tag) {
            Some(tag) if tag > last => {
                found[tag.index()] = Some(section.payload);
                last = tag;
            }
            Some(tag) => return Err(UnpackError::OutOfPlace(tag)),
            None if format::may_be_ignored(section.tag) => {}
            None => return Err(refuse(Unknown::Section(section.tag))),
        }
    }
    Ok(found)
}

fn parse(archive: &[u8]) -> Result<Parsed<'_>, UnpackError> {
    let mut rest = archive;
    if take(&mut rest, MAGIC.len()).ok() != Some(MAGIC) {
        return Err(UnpackError::NotAnArchive);
    }
    let [container_version] = take_array(&mut rest)?;
    let writer = first_section_as_writer(&mut rest);
    let newer_writer = writer
        .as_ref()
        .ok()
        .copied()
        .filter(|written_by| format::is_newer(written_by, WRITTEN_BY));
    let refuse = |unknown| refusal(newer_writer, unknown);
    if container_version != CONTAINER_VERSION {
        return Err(refuse(Unknown::ContainerVersion(container_version)));
    }
    let written_by = writer?;
    let found = sections_after_the_writer(rest, refuse)?;
    let payload = |tag: Tag| found[tag.index()].ok_or(UnpackError::Missing(tag));
    let (size, sha256) = original(payload(Tag::Original)?)?;
    let (profile, verified) = made(payload(Tag::Made)?)?;
    let (codecs, level, method) = codecs(payload(Tag::Codecs)?, refuse)?;
    let columns = payload(Tag::Columns)?;
    if method != profile.encoder().method() {
        return Err(UnpackError::ProfileAndMethod { profile, method });
    }
    Ok(Parsed {
        written_by,
        made: Made {
            level,
            profile,
            verified,
        },
        codecs,
        method,
        size,
        sha256,
        columns,
    })
}

pub fn inspect(archive: &[u8]) -> Result<Info, UnpackError> {
    let parsed = parse(archive)?;
    Ok(Info {
        archive: archive.len() as u64,
        original: parsed.size,
        sha256: parsed.sha256,
        written_by: parsed.written_by.to_owned(),
        container_version: CONTAINER_VERSION,
        level: parsed.made.level,
        profile: parsed.made.profile,
        verified: parsed.made.verified,
        columns: backend::inspect(parsed.method, parsed.columns)?,
        codecs: parsed.codecs,
    })
}

#[derive(Clone, Copy)]
pub struct PackOptions<'a> {
    pub level: Level,
    pub profile: Profile,
    pub verify: bool,
    pub codecs: CodecFactory<'a>,
}

impl Default for PackOptions<'static> {
    fn default() -> Self {
        Self {
            level: Level::HIGHEST,
            profile: Profile::default(),
            verify: true,
            codecs: codec::BUILT_IN,
        }
    }
}

#[derive(Debug)]
pub struct Packed {
    pub archive: Vec<u8>,
    pub report: Report,
}

struct Attempt {
    archive: Vec<u8>,
    sizes: Vec<ColumnSize>,
    names: BTreeMap<ColumnKey, String>,
    counts: Counts,
    verify_time: Duration,
}

fn pack_at(
    file: &[u8],
    sha256: &[u8; 32],
    level: Level,
    options: &PackOptions<'_>,
) -> Result<Attempt, LevelError> {
    let codecs = options.codecs;
    let mut codec = codecs(level).ok_or(LevelError::NoCodec)?;
    let (columns, counts) = split(file, level, codec.as_mut())?;
    let made = Made {
        level,
        profile: options.profile,
        verified: options.verify,
    };
    let mut section = Vec::new();
    let sizes = backend::encode(&columns, options.profile.encoder(), &mut section)?;
    let archive = write_archive(file, sha256, made, &section);
    drop(section);
    let names = sizes
        .iter()
        .filter_map(|size| Some((size.key, codec.column_name(size.key)?)))
        .collect();
    drop(columns);
    drop(codec);

    let verify_time = if options.verify {
        let start = Instant::now();
        let restored = unpack_with(&archive, codecs)?;
        if restored != file {
            return Err(LevelError::RestoresDifferently);
        }
        start.elapsed()
    } else {
        Duration::ZERO
    };
    Ok(Attempt {
        archive,
        sizes,
        names,
        counts,
        verify_time,
    })
}

pub fn pack(file: &[u8], options: &PackOptions<'_>) -> Result<Packed, PackError> {
    let start = Instant::now();
    let sha256: [u8; 32] = Sha256::digest(file).into();
    let mut stepped_down = Vec::new();
    for level in options.level.ladder() {
        match pack_at(file, &sha256, level, options) {
            Ok(Attempt {
                archive,
                sizes,
                names,
                counts,
                verify_time,
            }) => {
                let report = Report {
                    original: file.len() as u64,
                    archive: archive.len() as u64,
                    sha256,
                    profile: options.profile,
                    verified: options.verify,
                    requested: options.level,
                    level,
                    codecs: format::recorded(level, options.profile.encoder().method()),
                    stepped_down,
                    columns: sizes,
                    names,
                    counts,
                    pack_time: start.elapsed().saturating_sub(verify_time),
                    verify_time,
                };
                return Ok(Packed { archive, report });
            }
            Err(reason) => stepped_down.push(SteppedDown { level, reason }),
        }
    }
    Err(PackError::NothingRestores(stepped_down))
}

pub fn several_at_once<F: Sync, R: Send>(
    files: &[F],
    at_once: NonZeroUsize,
    pool: &ThreadPool,
    each: impl Fn(&F) -> R + Sync,
) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let lane = || {
        std::iter::from_fn(|| {
            let at = next.fetch_add(1, Ordering::Relaxed);
            files.get(at).map(|file| (at, pool.install(|| each(file))))
        })
        .collect::<Vec<_>>()
    };
    let mut done: Vec<(usize, R)> = std::thread::scope(|scope| {
        let lanes: Vec<_> = (0..at_once.get().min(files.len()))
            .map(|_| scope.spawn(lane))
            .collect();
        lanes
            .into_iter()
            .flat_map(|lane| {
                lane.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    done.sort_unstable_by_key(|&(at, _)| at);
    done.into_iter().map(|(_, result)| result).collect()
}

pub fn unpack(archive: &[u8]) -> Result<Vec<u8>, UnpackError> {
    unpack_with(archive, codec::BUILT_IN)
}

pub fn unpack_with(archive: &[u8], codecs: CodecFactory<'_>) -> Result<Vec<u8>, UnpackError> {
    let parsed = parse(archive)?;
    let level = parsed.made.level;
    let mut codec = codecs(level).ok_or(UnpackError::NoCodec(level))?;
    let columns = backend::decode(parsed.method, parsed.columns)?;

    let file = join(&columns, level, codec.as_mut(), parsed.size)?;
    if file.len() as u64 != parsed.size {
        return Err(UnpackError::WrongSize {
            restored: file.len() as u64,
            original: parsed.size,
        });
    }
    let restored: [u8; 32] = Sha256::digest(&file).into();
    if restored != parsed.sha256 {
        return Err(UnpackError::WrongHash {
            restored: hex(&restored),
            original: hex(&parsed.sha256),
        });
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use super::*;
    use crate::columns::{Column, ColumnWriter};

    const fn copy_tag_with_one_byte_offset(len_4_to_11: u8) -> u8 {
        (len_4_to_11 - 4) << 2 | 1
    }

    const SNAPPY_COMPRESSED: u32 = 64;

    fn replay(frames: &[(u32, u32, &[u8])]) -> Vec<u8> {
        let mut f = container::MAGIC.to_vec();
        f.extend_from_slice(&[0x4e, 0x16, 0xa2, 0x03, 0x49, 0x16, 0xa2, 0x03]);
        for &(command, tick, body) in frames {
            container::write_frame(&mut f, Command(command), tick, body);
        }
        f
    }

    fn raw_level() -> PackOptions<'static> {
        PackOptions {
            level: Level::Raw,
            ..PackOptions::default()
        }
    }

    fn round_trip_at_raw_level(file: &[u8]) -> Report {
        let Packed { archive, report } = pack(file, &raw_level()).expect("pack");
        assert_eq!(unpack(&archive).expect("unpack"), file);
        assert_eq!(report.original, file.len() as u64);
        assert_eq!(report.archive, archive.len() as u64);
        assert_eq!(report.level, Level::Raw);
        assert!(report.stepped_down.is_empty());
        let info = inspect(&archive).unwrap();
        assert_eq!(info.columns, report.columns);
        assert_eq!(
            (info.original, info.sha256),
            (report.original, report.sha256)
        );
        report
    }

    const GOOD_SNAPPY: &[u8] = &[
        14,
        0,
        b'a',
        copy_tag_with_one_byte_offset(5),
        1,
        1 << 2,
        b'x',
        b'y',
        5 << 2 | 2,
        2,
        0,
    ];
    const BAD_SNAPPY: &[u8] = &[5, 0, b'a', copy_tag_with_one_byte_offset(4), 9];
    const TEXT: &[u8] = b"tick tock tick tock tick tock tick tock, said the clock";

    fn compressed(raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        snappy::compress(raw, &mut out);
        out
    }

    fn frames_of_every_kind() -> Vec<u8> {
        replay(&[
            (1, 0xffff_ffff, b"file header"),
            (8 | SNAPPY_COMPRESSED, 0xffff_ffff, GOOD_SNAPPY),
            (7, 1, b"packet one"),
            (7 | SNAPPY_COMPRESSED, 2, &[0]),
            (7 | SNAPPY_COMPRESSED, 2, &compressed(TEXT)),
            (7 | SNAPPY_COMPRESSED, 2, BAD_SNAPPY),
            (7, 2, b""),
            (2, 3, b"stop"),
        ])
    }

    #[test]
    fn replay_with_frames_of_each_kind() {
        let r = round_trip_at_raw_level(&frames_of_every_kind());
        let c = &r.counts;
        assert_eq!(
            (
                c.frames,
                c.snappy_frames,
                c.snappy_recompressed,
                c.snappy_side_info,
                c.snappy_kept_raw,
                c.codec_fallbacks
            ),
            (8, 4, 2, 1, 1, 0)
        );
        assert_eq!(r.tail(), 0);
        let plain_body_bytes: u64 = [11, 10, 0, 4].iter().sum();
        let unwrapped_body_bytes: u64 = [14, 0, 55].iter().sum();
        assert_eq!(
            r.column(codec::column::BODIES).0,
            plain_body_bytes + unwrapped_body_bytes
        );
        let storage_flags = 4;
        let (preamble_bytes, tags, offset_bytes) = (1, 4, 3);
        assert_eq!(
            r.snappy_side().0,
            storage_flags + preamble_bytes + tags + offset_bytes
        );
        assert_eq!(
            r.column(snappy::column::KEPT_RAW).0,
            BAD_SNAPPY.len() as u64
        );
        let text = r.to_string();
        assert!(text.contains("NOT UNDERSTOOD: 1 snappy frames"), "{text}");
        assert!(text.contains("level     raw"), "{text}");
    }

    #[test]
    fn cut_off_replay_keeps_its_end_as_tail() {
        let file = replay(&[
            (7, 1, b"one"),
            (7 | SNAPPY_COMPRESSED, 2, GOOD_SNAPPY),
            (7, 3, b"three"),
        ]);
        for cut in 0..file.len() {
            let r = round_trip_at_raw_level(&file[..cut]);
            if cut < 16 {
                assert_eq!(r.tail(), cut as u64);
            }
        }
        let r = round_trip_at_raw_level(&file[..file.len() - 2]);
        assert_eq!(r.counts.frames, 2);
        assert_eq!(r.tail(), 6);
        assert!(r.to_string().contains("NOT UNDERSTOOD: 6 bytes"));
    }

    #[test]
    fn files_that_are_not_replays() {
        let noise: Vec<u8> = (0..100_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        for file in [
            &b""[..],
            b"x",
            b"just some text, repeated. just some text, repeated.",
            &noise,
        ] {
            let r = round_trip_at_raw_level(file);
            assert_eq!(r.counts.frames, 0);
            assert_eq!(r.tail(), file.len() as u64);
        }
    }

    #[test]
    fn more_frames_than_one_batch() {
        let body = compressed(TEXT);
        let frames: Vec<(u32, u32, &[u8])> = (0..FRAMES_PER_PARALLEL_BATCH as u32 * 2 + 3)
            .map(|i| match i % 3 {
                0 => (7 | SNAPPY_COMPRESSED, i, &body[..]),
                1 => (7, i, &TEXT[..(i as usize % TEXT.len())]),
                _ => (8 | SNAPPY_COMPRESSED, i, GOOD_SNAPPY),
            })
            .collect();
        let r = round_trip_at_raw_level(&replay(&frames));
        assert_eq!(r.counts.frames, frames.len() as u64);
        assert_eq!(r.counts.snappy_kept_raw, 0);
    }

    #[test]
    fn archive_is_the_same_on_one_thread_and_on_many() {
        let file = frames_of_every_kind();
        let on = |threads: usize| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap()
                .install(|| pack(&file, &raw_level()).unwrap().archive)
        };
        let one = on(1);
        assert_eq!(one, on(2));
        assert_eq!(one, on(7));
    }

    fn payloads(archive: &[u8]) -> Vec<(u8, Range<usize>)> {
        let mut rest = &archive[MAGIC.len() + 1..];
        std::iter::from_fn(|| {
            let section = format::next_section(&mut rest)?;
            let end = archive.len() - rest.len();
            Some((section.tag, end - section.payload.len()..end))
        })
        .collect()
    }

    fn payload_of(archive: &[u8], tag: Tag) -> Range<usize> {
        payloads(archive)
            .into_iter()
            .find(|(found, _)| *found == tag.code())
            .map(|(_, payload)| payload)
            .unwrap()
    }

    type Sections = Vec<(u8, Vec<u8>)>;

    fn rebuilt(archive: &[u8], edit: impl FnOnce(&mut Sections)) -> Vec<u8> {
        let mut sections: Sections = payloads(archive)
            .into_iter()
            .map(|(tag, payload)| (tag, archive[payload].to_vec()))
            .collect();
        edit(&mut sections);
        let mut out = archive[..MAGIC.len() + 1].to_vec();
        for (tag, payload) in sections {
            out.push(tag);
            varint::write(&mut out, payload.len() as u64);
            out.extend_from_slice(&payload);
        }
        out
    }

    #[test]
    fn sections_are_rebuilt_byte_for_byte() {
        let archive = pack(&frames_of_every_kind(), &raw_level()).unwrap().archive;
        assert_eq!(rebuilt(&archive, |_| {}), archive);
        let tags: Vec<u8> = payloads(&archive).iter().map(|(tag, _)| *tag).collect();
        assert_eq!(tags, Tag::IN_ORDER.map(Tag::code));
    }

    #[test]
    fn a_damaged_archive_is_refused_or_restores_the_original() {
        let file = replay(&[
            (7, 1, b"one"),
            (7 | SNAPPY_COMPRESSED, 2, GOOD_SNAPPY),
            (7 | SNAPPY_COMPRESSED, 2, BAD_SNAPPY),
            (7, 3, &[b'z'; 500]),
        ]);
        for profile in Profile::ALL {
            let options = PackOptions {
                profile,
                ..raw_level()
            };
            let archive = pack(&file, &options).unwrap().archive;
            let columns_start = payload_of(&archive, Tag::Columns).start;
            let written_by = payload_of(&archive, Tag::Writer);
            let mut flips_restoring_the_original = 0;
            for i in 0..archive.len() {
                for bit in [0x01, 0x10, 0x80] {
                    let mut bad = archive.clone();
                    bad[i] ^= bit;
                    match unpack(&bad) {
                        Err(_) => {}
                        Ok(restored) => {
                            assert_eq!(
                                restored, file,
                                "{profile:?}: flip at {i} gave a wrong file"
                            );
                            assert!(
                                i >= columns_start || written_by.contains(&i),
                                "{profile:?}: flip at {i} of the header ignored"
                            );
                            flips_restoring_the_original += 1;
                        }
                    }
                }
            }
            assert!(
                flips_restoring_the_original <= archive.len() / 8,
                "{profile:?}: {flips_restoring_the_original} flips were ignored"
            );
            for start in 0..columns_start {
                let mut zeroed = archive.clone();
                let end = (start + 4).min(archive.len());
                zeroed[start..end].fill(0);
                if zeroed != archive {
                    assert!(unpack(&zeroed).is_err(), "{profile:?}: zeros at {start}");
                }
            }
            for (_, payload) in payloads(&archive) {
                let length_at = payload.start - varint::len(payload.len() as u64);
                let mut huge = archive[..length_at].to_vec();
                varint::write(&mut huge, u64::MAX);
                huge.extend_from_slice(&archive[payload.start..]);
                assert!(
                    unpack(&huge).is_err(),
                    "{profile:?}: huge length at {length_at}"
                );
            }
            for cut in 0..archive.len() {
                assert!(
                    unpack(&archive[..cut]).is_err(),
                    "{profile:?}: cut at {cut} went unnoticed"
                );
            }
            let mut longer = archive.clone();
            longer.push(0);
            assert!(unpack(&longer).is_err());
        }
    }

    #[test]
    fn every_profile_is_recorded_and_restores() {
        for profile in Profile::ALL {
            assert_eq!(Profile::from_code(profile.code()), Some(profile));
            for verify in [true, false] {
                let options = PackOptions {
                    profile,
                    verify,
                    ..PackOptions::default()
                };
                let Packed { archive, report } = pack(&frames_of_every_kind(), &options).unwrap();
                assert_eq!(unpack(&archive).unwrap(), frames_of_every_kind());
                assert_eq!((report.profile, report.verified), (profile, verify));
                if !verify {
                    assert_eq!(report.verify_time, Duration::ZERO);
                }
                let info = inspect(&archive).unwrap();
                assert_eq!((info.profile, info.verified), (profile, verify));
                assert_eq!(info.columns, report.columns);
                assert_eq!(info.codecs, report.codecs);
                assert_eq!(info.container_version, CONTAINER_VERSION);
                let text = report.to_string();
                assert!(
                    text.contains(&format!("profile   {}", profile.name())),
                    "{text}"
                );
                assert_eq!(text.contains("NOT VERIFIED"), !verify, "{text}");
            }
        }
        assert_eq!(Profile::default(), Profile::Balanced);
        assert_eq!(Profile::from_code(3), None);
    }

    #[test]
    fn a_foreign_magic_another_container_version_and_a_profile_that_does_not_fit_are_refused() {
        let archive = pack(b"abc", &raw_level()).unwrap().archive;
        let mut foreign = archive.clone();
        foreign[..MAGIC.len()].copy_from_slice(b"FOREIGN!");
        assert!(matches!(unpack(&foreign), Err(UnpackError::NotAnArchive)));
        assert!(matches!(inspect(&foreign), Err(UnpackError::NotAnArchive)));
        let mut later = archive.clone();
        later[MAGIC.len()] = 7;
        let error = unpack(&later).unwrap_err();
        assert!(matches!(
            error,
            UnpackError::Unknown(Unknown::ContainerVersion(7))
        ));
        assert!(error.to_string().contains("container version 7"), "{error}");

        let info = inspect(&archive).unwrap();
        assert_eq!(info.written_by, WRITTEN_BY);
        let mut unreadable = archive.clone();
        unreadable[payload_of(&archive, Tag::Writer).start] = b' ';
        assert!(matches!(unpack(&unreadable), Err(UnpackError::WrittenBy)));

        let profile_at = payload_of(&archive, Tag::Made).start;
        assert_eq!(archive[profile_at], Profile::Balanced.code());
        let with = |at: usize, value: u8| {
            let mut changed = archive.clone();
            changed[at] = value;
            unpack(&changed)
        };
        assert!(matches!(
            with(profile_at, Profile::Light.code()),
            Err(UnpackError::ProfileAndMethod {
                profile: Profile::Light,
                method: Method::Lzma
            })
        ));
        let max_shares_the_method_of_balanced = with(profile_at, Profile::Max.code());
        assert_eq!(max_shares_the_method_of_balanced.unwrap(), b"abc");
        assert!(matches!(
            with(profile_at + 1, 0),
            Err(UnpackError::UnknownVerified(0))
        ));
        let back_end_id_at = payload_of(&archive, Tag::Codecs).end - 2;
        assert!(matches!(
            with(back_end_id_at, 9),
            Err(UnpackError::Unknown(Unknown::Codec(Codec {
                stage: Stage::BackEnd,
                id: 9,
                version: 0
            })))
        ));
    }

    #[test]
    fn profile_and_verified_codes_are_one_bit_each_so_no_single_flip_turns_one_into_another() {
        for profile in Profile::ALL {
            assert_eq!(profile.code().count_ones(), 1);
        }
        for verified in [VERIFIED, NOT_VERIFIED] {
            assert_eq!(verified.count_ones(), 1);
        }
    }

    const IGNORABLE: u8 = format::MAY_BE_IGNORED | 0x21;
    const REQUIRED: u8 = 0x21;

    #[test]
    fn an_unknown_section_that_may_be_ignored_is_skipped_and_an_unknown_required_one_refused() {
        let archive = pack(b"abc", &raw_level()).unwrap().archive;
        for at in 1..=Tag::IN_ORDER.len() {
            let with = |tag: u8| {
                rebuilt(&archive, |sections| {
                    sections.insert(at, (tag, b"from a later version".to_vec()))
                })
            };
            assert_eq!(unpack(&with(IGNORABLE)).unwrap(), b"abc", "at {at}");
            assert_eq!(
                inspect(&with(IGNORABLE)).unwrap().columns,
                inspect(&archive).unwrap().columns
            );
            let error = unpack(&with(REQUIRED)).unwrap_err();
            assert!(
                matches!(error, UnpackError::Unknown(Unknown::Section(REQUIRED))),
                "at {at}: {error}"
            );
            assert!(
                error.to_string().contains("damaged") && error.to_string().contains("section 33"),
                "{error}"
            );
        }
        let ignorable_first = rebuilt(&archive, |sections| {
            sections.insert(0, (IGNORABLE, Vec::new()))
        });
        assert!(matches!(
            unpack(&ignorable_first),
            Err(UnpackError::NoWriterFirst)
        ));
    }

    #[test]
    fn sections_out_of_order_repeated_or_missing_are_refused() {
        let archive = pack(b"abc", &raw_level()).unwrap().archive;
        let refused = |edit: &dyn Fn(&mut Sections)| {
            unpack(&rebuilt(&archive, |sections| edit(sections))).unwrap_err()
        };
        assert!(matches!(
            refused(&|sections| sections.swap(1, 2)),
            UnpackError::OutOfPlace(Tag::Original)
        ));
        assert!(matches!(
            refused(&|sections| sections.insert(3, sections[2].clone())),
            UnpackError::OutOfPlace(Tag::Made)
        ));
        for tag in &Tag::IN_ORDER[1..] {
            let error = refused(&|sections| sections.retain(|(found, _)| *found != tag.code()));
            assert!(
                matches!(error, UnpackError::Missing(missing) if missing == *tag),
                "{error}"
            );
        }
        assert!(matches!(
            refused(&|sections| {
                sections.remove(0);
            }),
            UnpackError::NoWriterFirst
        ));
        assert!(matches!(
            refused(&|sections| sections[2].1.push(0)),
            UnpackError::Malformed(Tag::Made)
        ));
        assert!(matches!(
            refused(&|sections| {
                sections[1].1.pop();
            }),
            UnpackError::Malformed(Tag::Original)
        ));
        assert!(matches!(
            refused(&|sections| sections[0].1 = b"1.0 0".to_vec()),
            UnpackError::WrittenBy
        ));
    }

    #[test]
    fn codecs_that_do_not_go_with_the_level_are_refused() {
        let archive = pack(b"abc", &raw_level()).unwrap().archive;
        let with_codecs = |codecs: &[KnownCodec]| {
            unpack(&rebuilt(&archive, |sections| {
                sections[3].1 = format::write_codecs(codecs)
            }))
        };
        let lzma = |level| format::recorded(level, Method::Lzma);
        assert_eq!(with_codecs(&lzma(Level::Raw)).unwrap(), b"abc");
        let entities = lzma(Level::Entities);
        for (problem, codecs) in [
            ("no codecs", vec![]),
            ("no back end", entities[..3].to_vec()),
            ("no level", entities[1..].to_vec()),
            ("raw level with a message codec", {
                let mut codecs = lzma(Level::Raw);
                codecs.insert(1, entities[1]);
                codecs
            }),
            ("entities without the entity codec", {
                let mut codecs = entities.clone();
                codecs.remove(2);
                codecs
            }),
            ("out of order", {
                let mut codecs = entities.clone();
                codecs.swap(1, 2);
                codecs
            }),
        ] {
            assert!(
                matches!(with_codecs(&codecs), Err(UnpackError::CodecsDoNotFit)),
                "{problem}"
            );
        }
        let mut twice = lzma(Level::Raw);
        twice.extend(lzma(Level::Raw));
        twice.extend(lzma(Level::Raw));
        assert!(matches!(
            with_codecs(&twice),
            Err(UnpackError::Malformed(Tag::Codecs))
        ));
    }

    fn with_writer(archive: &[u8], version: &str) -> Vec<u8> {
        rebuilt(archive, |sections| {
            sections[0].1 = version.as_bytes().to_vec()
        })
    }

    #[test]
    fn an_archive_from_a_newer_version_asks_for_an_upgrade_only_when_something_is_unknown() {
        let archive = pack(b"abc", &raw_level()).unwrap().archive;
        let newer = with_writer(&archive, "999.0.0");
        assert_eq!(unpack(&newer).unwrap(), b"abc");
        assert_eq!(inspect(&newer).unwrap().written_by, "999.0.0");

        let mut unknown_container = newer.clone();
        unknown_container[MAGIC.len()] = 1;
        let required_section = rebuilt(&newer, |sections| {
            sections.insert(2, (REQUIRED, Vec::new()))
        });
        let unknown_stage = rebuilt(&newer, |sections| sections[3].1.extend([9, 0, 0]));
        let later_back_end = rebuilt(&newer, |sections| {
            let last = sections[3].1.len() - 1;
            sections[3].1[last] = 1;
        });
        for (what, newer) in [
            ("container version 1", unknown_container),
            ("required section 33", required_section),
            ("stage 9", unknown_stage),
            ("back end 0 version 1", later_back_end),
        ] {
            let error = unpack(&newer).unwrap_err();
            assert!(
                matches!(error, UnpackError::Newer { .. }),
                "{what}: {error}"
            );
            let message = error.to_string();
            assert!(
                message.contains(&format!(
                    "written by remcoder 999.0.0, this is {WRITTEN_BY}: upgrade to read it"
                )) && message.ends_with(what),
                "{message}"
            );
            let same_version = with_writer(&newer, WRITTEN_BY);
            let error = unpack(&same_version).unwrap_err();
            assert!(
                matches!(error, UnpackError::Unknown(_)) && error.to_string().ends_with(what),
                "{what}: {error}"
            );
        }
        let required_section_older = with_writer(
            &rebuilt(&archive, |sections| {
                sections.insert(2, (REQUIRED, Vec::new()))
            }),
            "0.0.0",
        );
        assert!(matches!(
            unpack(&required_section_older),
            Err(UnpackError::Unknown(Unknown::Section(REQUIRED)))
        ));
    }

    const WORDS: ColumnKey = ColumnKey::new(Layer::Message, 5);
    const WORD_LENGTHS: ColumnKey = ColumnKey::new(Layer::Message, 6);

    struct ReversingThatRefusesBang;

    impl FrameCodec for ReversingThatRefusesBang {
        fn split(
            &mut self,
            _command: u32,
            _tick: u32,
            body: &[u8],
            out: &mut Columns,
        ) -> Result<(), SplitError> {
            out.push_int(WORD_LENGTHS, body.len() as u64)?;
            if body.starts_with(b"!") {
                out.push_bytes(WORDS, b"rubbish that must not reach the archive")?;
                return Err(SplitError::unsupported(Layer::Message, "starts with !"));
            }
            let reversed: Vec<u8> = body.iter().rev().copied().collect();
            out.push_bytes(WORDS, &reversed)
        }

        fn join(
            &mut self,
            _command: u32,
            _tick: u32,
            cols: &mut ColumnReader<'_>,
        ) -> Result<Vec<u8>, JoinError> {
            let len = cols.count(WORD_LENGTHS)?;
            Ok(cols.bytes(WORDS, len)?.iter().rev().copied().collect())
        }
        fn column_name(&self, key: ColumnKey) -> Option<String> {
            (key == WORDS).then(|| "reversed words".to_string())
        }
    }

    struct JoinsWithoutReversing;

    impl FrameCodec for JoinsWithoutReversing {
        fn split(
            &mut self,
            command: u32,
            tick: u32,
            body: &[u8],
            out: &mut Columns,
        ) -> Result<(), SplitError> {
            ReversingThatRefusesBang.split(command, tick, body, out)
        }

        fn join(
            &mut self,
            _command: u32,
            _tick: u32,
            cols: &mut ColumnReader<'_>,
        ) -> Result<Vec<u8>, JoinError> {
            let len = cols.count(WORD_LENGTHS)?;
            Ok(cols.bytes(WORDS, len)?.to_vec())
        }
    }

    struct WritesBytesIntoContainerIntColumn;

    impl FrameCodec for WritesBytesIntoContainerIntColumn {
        fn split(
            &mut self,
            _command: u32,
            _tick: u32,
            body: &[u8],
            out: &mut Columns,
        ) -> Result<(), SplitError> {
            out.push_bytes(container::column::COMMANDS, body)
        }

        fn join(
            &mut self,
            _command: u32,
            _tick: u32,
            _cols: &mut ColumnReader<'_>,
        ) -> Result<Vec<u8>, JoinError> {
            Ok(Vec::new())
        }
    }

    #[derive(Default)]
    struct DeferringBodiesToFinish {
        kept: Vec<u8>,
        fail_at_finish: bool,
    }

    impl FrameCodec for DeferringBodiesToFinish {
        fn split(
            &mut self,
            _command: u32,
            _tick: u32,
            body: &[u8],
            out: &mut Columns,
        ) -> Result<(), SplitError> {
            self.kept.extend_from_slice(body);
            out.push_int(WORD_LENGTHS, body.len() as u64)
        }

        fn join(
            &mut self,
            _command: u32,
            _tick: u32,
            cols: &mut ColumnReader<'_>,
        ) -> Result<Vec<u8>, JoinError> {
            let len = cols.count(WORD_LENGTHS)?;
            Ok(cols.bytes(WORDS, len)?.to_vec())
        }

        fn finish(&mut self, out: &mut dyn ColumnWriter) -> Result<(), SplitError> {
            if self.fail_at_finish {
                return Err(SplitError::unsupported(Layer::Entity, "cannot finish"));
            }
            out.push_bytes(WORDS, &self.kept)
        }
    }

    #[test]
    fn a_codec_may_write_columns_after_the_last_frame() {
        let file = words();
        let codecs = |level| match level {
            Level::Raw => boxed(RawCodec),
            Level::Messages => boxed(DeferringBodiesToFinish::default()),
            Level::Entities => boxed(DeferringBodiesToFinish {
                fail_at_finish: true,
                ..DeferringBodiesToFinish::default()
            }),
        };
        let options = PackOptions {
            level: Level::Entities,
            codecs: &codecs,
            ..PackOptions::default()
        };
        let Packed { archive, report } = pack(&file, &options).unwrap();
        assert_eq!(unpack_with(&archive, &codecs).unwrap(), file);
        assert_eq!(report.level, Level::Messages);
        assert!(matches!(
            &report.stepped_down[..],
            [SteppedDown {
                level: Level::Entities,
                reason: LevelError::Split(SplitError::Unsupported { reason, .. })
            }] if reason == "cannot finish"
        ));
        let all_five_bodies_the_codec_saw = 3 + 55 + 8 + 30 + 10;
        assert_eq!(report.column(WORDS).0, all_five_bodies_the_codec_saw);
        assert_eq!(report.column(codec::column::BODIES).0, 0);
    }

    fn boxed(codec: impl FrameCodec + 'static) -> Option<Box<dyn FrameCodec>> {
        Some(Box::new(codec))
    }

    fn words() -> Vec<u8> {
        replay(&[
            (1, 0, b"one"),
            (7 | SNAPPY_COMPRESSED, 1, &compressed(TEXT)),
            (7, 2, b"!refused"),
            (7 | SNAPPY_COMPRESSED, 3, BAD_SNAPPY),
            (
                7 | SNAPPY_COMPRESSED,
                4,
                &compressed(b"!refused too, after unwrapping"),
            ),
            (2, 5, b"palindrome"),
        ])
    }

    #[test]
    fn a_working_codec_is_used_and_its_refusals_are_stored_raw() {
        let file = words();
        let codecs = |level| match level {
            Level::Raw => boxed(RawCodec),
            Level::Messages => boxed(ReversingThatRefusesBang),
            Level::Entities => None,
        };
        let options = PackOptions {
            level: Level::Messages,
            codecs: &codecs,
            ..PackOptions::default()
        };
        let Packed { archive, report } = pack(&file, &options).unwrap();
        assert_eq!(unpack_with(&archive, &codecs).unwrap(), file);
        assert_eq!(report.level, Level::Messages);
        assert!(report.stepped_down.is_empty());
        assert_eq!(report.counts.codec_fallbacks, 2);
        let reason = report.counts.first_fallback.as_deref().unwrap();
        assert!(reason.contains("starts with !"), "{reason}");
        assert!(
            report
                .to_string()
                .contains("NOT UNDERSTOOD: 2 frame bodies")
        );
        let three_bodies_taken_without_the_rubbish_of_refusals = 3 + 55 + 10;
        assert_eq!(
            report.column(WORDS).0,
            three_bodies_taken_without_the_rubbish_of_refusals
        );
        assert_eq!(report.column(WORD_LENGTHS).0, 3);
        let two_refused_bodies_without_the_broken_snappy_frame = 8 + 30;
        assert_eq!(
            report.column(codec::column::BODIES).0,
            two_refused_bodies_without_the_broken_snappy_frame
        );
        assert_eq!(report.column(container::column::FALLBACK).0, 5);
        let raw_only = |level| match level {
            Level::Raw => boxed(RawCodec),
            _ => None,
        };
        assert!(matches!(
            unpack_with(&archive, &raw_only),
            Err(UnpackError::NoCodec(Level::Messages))
        ));
    }

    #[test]
    fn pack_steps_down_when_a_level_does_not_restore() {
        let file = words();
        let codecs = |level| match level {
            Level::Raw => boxed(RawCodec),
            Level::Messages => boxed(ReversingThatRefusesBang),
            Level::Entities => boxed(JoinsWithoutReversing),
        };
        let options = PackOptions {
            level: Level::Entities,
            codecs: &codecs,
            ..PackOptions::default()
        };
        let Packed { archive, report } = pack(&file, &options).unwrap();
        assert_eq!(unpack_with(&archive, &codecs).unwrap(), file);
        assert_eq!(
            (report.requested, report.level),
            (Level::Entities, Level::Messages)
        );
        assert_eq!(report.stepped_down.len(), 1);
        assert_eq!(report.stepped_down[0].level, Level::Entities);
        assert!(matches!(
            report.stepped_down[0].reason,
            LevelError::DoesNotRestore(UnpackError::WrongHash { .. })
        ));
        assert!(report.to_string().contains("not entities: "));
    }

    #[test]
    fn pack_steps_down_past_broken_and_missing_levels_to_raw() {
        let file = words();
        let codecs = |level| match level {
            Level::Raw => boxed(RawCodec),
            Level::Messages => None,
            Level::Entities => boxed(WritesBytesIntoContainerIntColumn),
        };
        let options = PackOptions {
            level: Level::Entities,
            codecs: &codecs,
            ..PackOptions::default()
        };
        let Packed { archive, report } = pack(&file, &options).unwrap();
        assert_eq!(unpack(&archive).unwrap(), file);
        assert_eq!(report.level, Level::Raw);
        assert!(matches!(
            report.stepped_down[..],
            [
                SteppedDown {
                    level: Level::Entities,
                    reason: LevelError::Split(SplitError::KindMismatch { .. })
                },
                SteppedDown {
                    level: Level::Messages,
                    reason: LevelError::NoCodec
                }
            ]
        ));
        let packed_at_raw_level_directly = pack(&file, &raw_level()).unwrap().archive;
        assert_eq!(archive, packed_at_raw_level_directly);
    }

    #[test]
    fn this_build_packs_at_the_highest_level() {
        let Packed { archive, report } =
            pack(&frames_of_every_kind(), &PackOptions::default()).unwrap();
        assert_eq!(unpack(&archive).unwrap(), frames_of_every_kind());
        assert_eq!(
            (report.requested, report.level),
            (Level::HIGHEST, Level::HIGHEST)
        );
        assert!(report.stepped_down.is_empty());
    }

    #[test]
    fn pack_fails_loudly_when_nothing_restores() {
        let codecs = |_| boxed(JoinsWithoutReversing);
        let options = PackOptions {
            level: Level::Messages,
            codecs: &codecs,
            ..PackOptions::default()
        };
        let raw_level_never_asks_the_codec = pack(&words(), &options).unwrap().report.level;
        assert_eq!(raw_level_never_asks_the_codec, Level::Raw);
        let codecs_without_raw = |level| match level {
            Level::Raw => None,
            _ => boxed(JoinsWithoutReversing),
        };
        let options = PackOptions {
            level: Level::Messages,
            codecs: &codecs_without_raw,
            ..PackOptions::default()
        };
        let PackError::NothingRestores(steps) = pack(&words(), &options).unwrap_err();
        assert_eq!(steps.len(), 2);
    }

    #[test]
    fn columns_are_named_by_this_crate_then_by_their_layer() {
        assert_eq!(column_name(container::column::TICK_DELTAS), "frame ticks");
        assert_eq!(
            column_name(ColumnKey::new(Layer::Entity, 5)),
            "entity column 5"
        );
        let codecs = |level| match level {
            Level::Raw => boxed(RawCodec),
            Level::Messages => boxed(ReversingThatRefusesBang),
            Level::Entities => None,
        };
        let options = PackOptions {
            level: Level::Messages,
            codecs: &codecs,
            ..PackOptions::default()
        };
        let report = pack(&words(), &options).unwrap().report;
        assert_eq!(report.column_name(WORDS), "reversed words");
        assert_eq!(report.column_name(WORD_LENGTHS), column_name(WORD_LENGTHS));
        assert_eq!(
            report.column_name(container::column::TICK_DELTAS),
            "frame ticks"
        );
    }

    #[test]
    fn columns_of_a_split_are_what_the_layers_say() {
        let (store, _) = split(&frames_of_every_kind(), Level::Raw, &mut RawCodec).unwrap();
        let columns = Columns::from(&store);
        assert_eq!(
            columns.0[&container::column::COMMANDS],
            Column::Ints(vec![1, 72, 7, 71, 71, 71, 7, 2])
        );
        let minus_one = u64::from(0u32.wrapping_sub(1));
        assert_eq!(
            columns.0[&container::column::TICK_DELTAS],
            Column::Ints(vec![minus_one, 0, 2, 1, 0, 0, 0, 1])
        );
        assert_eq!(
            columns.0[&snappy::column::STORAGE],
            Column::Ints(vec![1, 2, 2, 0])
        );
        assert_eq!(
            columns.0[&codec::column::LENGTHS],
            Column::Ints(vec![11, 14, 10, 0, 55, 0, 4])
        );
        assert!(!columns.0.contains_key(&container::column::FALLBACK));
    }
}
