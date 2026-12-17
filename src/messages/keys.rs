use crate::columns::{ColumnKey, Layer};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Kind {
    Tag = 1,
    Varint = 2,
    Fixed32 = 3,
    Fixed64 = 4,
    Len = 5,
    Bytes = 6,
    Form = 7,
    RawLen = 8,
    Raw = 9,
    Count = 10,
    MessageType = 11,
    TailBits = 12,
    Tail = 13,
    UserCmd = 14,
    StringTable = 15,
    Param = 16,
}

impl Kind {
    pub fn is_bytes(self) -> bool {
        matches!(self, Kind::Bytes | Kind::Raw | Kind::Tail)
    }

    const ALL: [Kind; 16] = [
        Kind::Tag,
        Kind::Varint,
        Kind::Fixed32,
        Kind::Fixed64,
        Kind::Len,
        Kind::Bytes,
        Kind::Form,
        Kind::RawLen,
        Kind::Raw,
        Kind::Count,
        Kind::MessageType,
        Kind::TailBits,
        Kind::Tail,
        Kind::UserCmd,
        Kind::StringTable,
        Kind::Param,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Top {
    Frame(u32),
    Message(u32),
    Packet,
}

impl Top {
    fn bits(self) -> u64 {
        match self {
            Top::Message(t) => u64::from(t.min(0x7ffe)),
            Top::Packet => 0x7fff,
            Top::Frame(c) => 0x8000 | u64::from(c.min(0x7fff)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Path(u64);

impl Path {
    pub const ROOT: Path = Path(0);

    pub fn field(self, number: u32) -> Path {
        let h = (self.0 ^ u64::from(number)).wrapping_add(0x9e37_79b9_7f4a_7c15);
        let h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        Path(h ^ (h >> 31))
    }
}

const KIND_SHIFT: u32 = 56;
const TOP_SHIFT: u32 = 40;
pub(super) const PATH_HASH_MASK: u64 = (1 << TOP_SHIFT) - 1;

pub fn key(kind: Kind, top: Top, path: Path) -> ColumnKey {
    ColumnKey {
        layer: Layer::Message,
        id: ((kind as u64) << KIND_SHIFT) | (top.bits() << TOP_SHIFT) | (path.0 & PATH_HASH_MASK),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Described {
    pub kind: Option<Kind>,
    pub top: Top,
}

pub fn describe(key: ColumnKey) -> Option<Described> {
    if key.layer != Layer::Message {
        return None;
    }
    let kind = Kind::ALL
        .iter()
        .copied()
        .find(|k| *k as u64 == key.id >> KIND_SHIFT);
    let t = (key.id >> TOP_SHIFT) & 0xffff;
    let top = match t {
        0x7fff => Top::Packet,
        t if t & 0x8000 != 0 => Top::Frame((t & 0x7fff) as u32),
        t => Top::Message(t as u32),
    };
    Some(Described { kind, top })
}
