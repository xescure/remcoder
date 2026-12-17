use pbdems2::entity::{
    BareCharEncoding, ClassEntry, DecodeProfile, FlattenedField, FlattenedSerializer,
    FlattenedSerializerDefinition, PreciseQAngleMode,
};

use crate::pb;

const SYMBOLIC_ARRAY_LENGTHS: &[(&str, usize)] = &[
    ("MAX_ABILITY_DRAFT_ABILITIES", 48),
    ("DOTA_ABILITY_DRAFT_HEROES_PER_GAME", 10),
];
const POINTER_TYPES: &[&str] = &["CBodyComponentDCGBaseAnimating"];
const DYNAMIC_SERIALIZER_TYPES: &[&str] = &["m_SpeechBubbles", "DOTA_CombatLogQueryProgress"];

pub const DECODE_PROFILE: DecodeProfile =
    DecodeProfile::new(BareCharEncoding::UnsignedVarint, PreciseQAngleMode::Raw)
        .with_pitch_yaw_qangles()
        .with_symbolic_array_lengths(SYMBOLIC_ARRAY_LENGTHS)
        .with_pointer_types(POINTER_TYPES)
        .with_dynamic_serializer_types(DYNAMIC_SERIALIZER_TYPES);

pub const SVC_PACKET_ENTITIES: u32 = 55;

#[derive(Debug)]
pub enum Error {
    Proto(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Proto(m) => write!(f, "protobuf: {m}"),
        }
    }
}

pub fn decode_send_tables(body: &[u8]) -> Result<FlattenedSerializer, Error> {
    let data = pb::fields(body)
        .find(|(f, _)| *f == 1)
        .and_then(|(_, v)| v.bytes())
        .ok_or(Error::Proto("send tables data"))?;
    let mut p = 0;
    pb::varint(data, &mut p).ok_or(Error::Proto("send tables size"))?;
    let (mut serializers, mut symbols, mut fields) = (Vec::new(), Vec::new(), Vec::new());
    for (f, v) in pb::fields(&data[p..]) {
        let Some(b) = v.bytes() else { continue };
        match f {
            1 => {
                let (mut name, mut idx) = (None, Vec::new());
                for (f, v) in pb::fields(b) {
                    match f {
                        1 => name = v.i32(),
                        3 => pb::push_packed_or_unpacked_i32(&mut idx, v),
                        _ => {}
                    }
                }
                serializers.push(FlattenedSerializerDefinition::new(name, idx));
            }
            2 => {
                symbols.push(signed_varint_typedef_as_int32(
                    String::from_utf8_lossy(b).into_owned(),
                ));
            }
            3 => {
                let (mut ty, mut name, mut bits, mut lo, mut hi) = (None, None, None, None, None);
                let (mut flags, mut ser, mut node, mut enc, mut poly) =
                    (None, None, None, None, false);
                for (f, v) in pb::fields(b) {
                    match f {
                        1 => ty = v.i32(),
                        2 => name = v.i32(),
                        3 => bits = v.i32(),
                        4 => lo = v.f32(),
                        5 => hi = v.f32(),
                        6 => flags = v.i32(),
                        7 => ser = v.i32(),
                        9 => node = v.i32(),
                        10 => enc = v.i32(),
                        11 => poly = true,
                        _ => {}
                    }
                }
                fields.push(
                    FlattenedField::new(ty, name)
                        .with_bit_count(bits)
                        .with_range(lo, hi)
                        .with_encode_flags(flags)
                        .with_serializer_name_sym(ser)
                        .with_send_node_sym(node)
                        .with_encoder_sym(enc)
                        .with_polymorphic(poly),
                );
            }
            _ => {}
        }
    }
    Ok(FlattenedSerializer::new(serializers, symbols, fields))
}

fn signed_varint_typedef_as_int32(symbol: String) -> String {
    if symbol == "CEntityIndex" {
        "int32".into()
    } else {
        symbol
    }
}

pub fn decode_class_info(body: &[u8]) -> Result<Vec<ClassEntry>, Error> {
    let mut classes = Vec::new();
    for (f, v) in pb::fields(body) {
        if f != 1 {
            continue;
        }
        let (mut id, mut net, mut table) = (0, String::new(), String::new());
        for (f, v) in pb::fields(v.bytes().ok_or(Error::Proto("class"))?) {
            match f {
                1 => id = v.i32().unwrap_or_default(),
                2 => net = v.string().unwrap_or_default(),
                3 => table = v.string().unwrap_or_default(),
                _ => {}
            }
        }
        classes.push(ClassEntry::new(id, net, table));
    }
    Ok(classes)
}

impl std::error::Error for Error {}
