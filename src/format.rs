use std::fmt;

use crate::backend::Method;
use crate::codec::Level;
use crate::varint;

pub const CONTAINER_VERSION: u8 = 0;
pub const MAY_BE_IGNORED: u8 = 0x80;
pub const LONGEST_WRITER: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tag {
    Writer,
    Original,
    Made,
    Codecs,
    Columns,
}

impl Tag {
    pub const IN_ORDER: [Tag; 5] = [
        Tag::Writer,
        Tag::Original,
        Tag::Made,
        Tag::Codecs,
        Tag::Columns,
    ];

    pub const fn code(self) -> u8 {
        match self {
            Tag::Writer => 1,
            Tag::Original => 2,
            Tag::Made => 3,
            Tag::Codecs => 4,
            Tag::Columns => 5,
        }
    }

    pub fn from_code(code: u8) -> Option<Tag> {
        Tag::IN_ORDER.into_iter().find(|tag| tag.code() == code)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Tag::Writer => "writer",
            Tag::Original => "original",
            Tag::Made => "made",
            Tag::Codecs => "codecs",
            Tag::Columns => "columns",
        }
    }

    pub const fn index(self) -> usize {
        self as usize
    }
}

pub fn write_section(out: &mut Vec<u8>, tag: Tag, payload: &[u8]) {
    out.push(tag.code());
    varint::write(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Section<'a> {
    pub tag: u8,
    pub payload: &'a [u8],
}

pub fn next_section<'a>(rest: &mut &'a [u8]) -> Option<Section<'a>> {
    let (&tag, mut after_tag) = rest.split_first()?;
    let len = usize::try_from(varint::take(&mut after_tag)?).ok()?;
    let (payload, after) = after_tag.split_at_checked(len)?;
    *rest = after;
    Some(Section { tag, payload })
}

pub const fn may_be_ignored(tag: u8) -> bool {
    tag & MAY_BE_IGNORED != 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    Level,
    Messages,
    Entities,
    BackEnd,
}

impl Stage {
    pub const ALL: [Stage; 4] = [
        Stage::Level,
        Stage::Messages,
        Stage::Entities,
        Stage::BackEnd,
    ];

    pub const fn code(self) -> u8 {
        match self {
            Stage::Level => 0,
            Stage::Messages => 1,
            Stage::Entities => 2,
            Stage::BackEnd => 3,
        }
    }

    pub fn from_code(code: u8) -> Option<Stage> {
        Stage::ALL.into_iter().find(|stage| stage.code() == code)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Stage::Level => "level",
            Stage::Messages => "message codec",
            Stage::Entities => "entity codec",
            Stage::BackEnd => "back end",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Codec {
    pub stage: Stage,
    pub id: u64,
    pub version: u64,
}

impl fmt::Display for Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} version {}",
            self.stage.name(),
            self.id,
            self.version
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KnownCodec {
    pub codec: Codec,
    pub name: &'static str,
}

const FRAMES_VERSION: u64 = 0;
const BACK_END_VERSION: u64 = 0;

const MESSAGE_FIELDS: KnownCodec = KnownCodec {
    codec: Codec {
        stage: Stage::Messages,
        id: 0,
        version: 0,
    },
    name: "fields",
};

const ENTITY_CLASS_FIELDS: KnownCodec = KnownCodec {
    codec: Codec {
        stage: Stage::Entities,
        id: 0,
        version: 0,
    },
    name: "class fields",
};

fn level_codec(level: Level) -> KnownCodec {
    KnownCodec {
        codec: Codec {
            stage: Stage::Level,
            id: u64::from(level.code()),
            version: FRAMES_VERSION,
        },
        name: level.name(),
    }
}

fn back_end_codec(method: Method) -> KnownCodec {
    KnownCodec {
        codec: Codec {
            stage: Stage::BackEnd,
            id: u64::from(method.code()),
            version: BACK_END_VERSION,
        },
        name: method.name(),
    }
}

pub fn registry() -> impl Iterator<Item = KnownCodec> {
    Level::ALL
        .into_iter()
        .map(level_codec)
        .chain([MESSAGE_FIELDS, ENTITY_CLASS_FIELDS])
        .chain(Method::ALL.into_iter().map(back_end_codec))
}

pub fn known(codec: Codec) -> Option<KnownCodec> {
    registry().find(|known| known.codec == codec)
}

pub fn recorded(level: Level, method: Method) -> Vec<KnownCodec> {
    let mut codecs = vec![level_codec(level)];
    if level >= Level::Messages {
        codecs.push(MESSAGE_FIELDS);
    }
    if level >= Level::Entities {
        codecs.push(ENTITY_CLASS_FIELDS);
    }
    codecs.push(back_end_codec(method));
    codecs
}

pub fn level_of(codecs: &[KnownCodec]) -> Option<Level> {
    id_at(codecs, Stage::Level).and_then(Level::from_code)
}

pub fn method_of(codecs: &[KnownCodec]) -> Option<Method> {
    id_at(codecs, Stage::BackEnd).and_then(Method::from_code)
}

fn id_at(codecs: &[KnownCodec], stage: Stage) -> Option<u8> {
    codecs
        .iter()
        .find(|known| known.codec.stage == stage)
        .and_then(|known| u8::try_from(known.codec.id).ok())
}

pub fn write_codecs(codecs: &[KnownCodec]) -> Vec<u8> {
    let mut out = Vec::new();
    for known in codecs {
        out.push(known.codec.stage.code());
        varint::write(&mut out, known.codec.id);
        varint::write(&mut out, known.codec.version);
    }
    out
}

pub fn is_readable_writer(version: &str) -> bool {
    (1..=LONGEST_WRITER).contains(&version.len()) && version.bytes().all(|b| b.is_ascii_graphic())
}

fn release_numbers(version: &str) -> Option<[u64; 3]> {
    let core = version.split(['-', '+']).next()?;
    let mut numbers = core.split('.').map(|part| part.parse::<u64>().ok());
    let release = [numbers.next()??, numbers.next()??, numbers.next()??];
    numbers.next().is_none().then_some(release)
}

pub fn is_newer(written_by: &str, this: &str) -> bool {
    matches!(
        (release_numbers(written_by), release_numbers(this)),
        (Some(written_by), Some(this)) if written_by > this
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_are_read_back_as_written_and_never_past_the_end() {
        let mut out = Vec::new();
        write_section(&mut out, Tag::Writer, b"1.2.3");
        write_section(&mut out, Tag::Columns, &[7; 300]);
        let mut rest = &out[..];
        assert_eq!(
            next_section(&mut rest),
            Some(Section {
                tag: 1,
                payload: b"1.2.3"
            })
        );
        assert_eq!(next_section(&mut rest).map(|s| s.payload.len()), Some(300));
        assert!(rest.is_empty());
        assert_eq!(next_section(&mut rest), None);
        for cut in 0..out.len() {
            let mut rest = &out[..cut];
            let whole = std::iter::from_fn(|| next_section(&mut rest)).count();
            assert!(whole < 2 || cut == out.len(), "cut at {cut}");
        }
        let huge_length = [
            5, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01,
        ];
        assert_eq!(next_section(&mut &huge_length[..]), None);
        let longer_than_the_rest = [5, 3, 1, 2];
        assert_eq!(next_section(&mut &longer_than_the_rest[..]), None);
    }

    #[test]
    fn tags_and_stages_round_trip_and_known_tags_are_required() {
        for tag in Tag::IN_ORDER {
            assert_eq!(Tag::from_code(tag.code()), Some(tag));
            assert!(!may_be_ignored(tag.code()));
            assert_eq!(Tag::IN_ORDER[tag.index()], tag);
        }
        assert!(Tag::IN_ORDER.is_sorted());
        assert_eq!(Tag::from_code(0), None);
        for stage in Stage::ALL {
            assert_eq!(Stage::from_code(stage.code()), Some(stage));
        }
        assert_eq!(Stage::from_code(4), None);
    }

    #[test]
    fn every_level_and_method_records_only_codecs_this_build_reads() {
        for level in Level::ALL {
            for method in Method::ALL {
                let codecs = recorded(level, method);
                assert!(codecs.iter().all(|c| known(c.codec) == Some(*c)));
                assert_eq!(level_of(&codecs), Some(level));
                assert_eq!(method_of(&codecs), Some(method));
                let stages: Vec<Stage> = codecs.iter().map(|c| c.codec.stage).collect();
                assert!(stages.is_sorted());
                assert_eq!(stages.len(), 2 + level.code() as usize);
            }
        }
        let later = Codec {
            version: 1,
            ..MESSAGE_FIELDS.codec
        };
        assert_eq!(known(later), None);
        assert_eq!(later.to_string(), "message codec 0 version 1");
    }

    #[test]
    fn writer_versions_compare_by_release_numbers() {
        assert!(is_newer("0.0.2", "0.0.1"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("1.0.0-rc.1", "0.9.0"));
        assert!(!is_newer("0.0.1", "0.0.1"));
        assert!(!is_newer("0.0.1", "0.1.0"));
        assert!(!is_newer("garbage", "0.0.1"));
        assert!(!is_newer("1.2", "0.0.1"));
        assert!(!is_newer("1.2.3.4", "0.0.1"));
        assert!(is_readable_writer("0.0.1"));
        assert!(!is_readable_writer(""));
        assert!(!is_readable_writer("0.0 1"));
        assert!(!is_readable_writer(&"9".repeat(LONGEST_WRITER + 1)));
    }
}
