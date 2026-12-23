use pbdems2::DecodeLimits;
use pbdems2::entity::field_path::FieldPath;
use pbdems2::entity::{ClassInfo, Decoder, Serializer, SerializerContainer, SerializerField};
use rustc_hash::FxHashMap;

use super::PacketEntities;
use super::WalkError;
use super::bits::{BitIo, NOT_A_NUMBER_WIDTH, Num, Site};
use super::path;

pub struct Schema<'a> {
    pub classes: &'a ClassInfo,
    pub serializers: &'a SerializerContainer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Fixed {
    IndexDelta,
    Command,
    PvsBits,
    CreateClass,
    CreateSerial,
    CreateExtra,
    Trailer,
    SerializedEntities,
}

pub const FIRST_INTERNED: u32 = 16;

const ENTITY_INDEX_BITS: u32 = 14;
const MAX_ENTITY_INDEX: i64 = (1 << ENTITY_INDEX_BITS) - 1;
const SERIAL_BITS: u32 = 17;
const CMD_LEAVE: u64 = 1;
const CMD_CREATE_DELETE: u64 = 2;

#[derive(Clone, Default)]
pub struct WalkState {
    live_entity_by_slot: Vec<Option<Live>>,
    new_entities_by_slot: Vec<u32>,
    group_by_name_in_first_appearance_order: FxHashMap<String, u32>,
    value_group_and_role_by_class_and_path: FxHashMap<(i32, u64), (u32, CrossFieldRole)>,
    path_op_group_by_class: FxHashMap<i32, u32>,
    reused_path_buffer: Vec<(FieldPath, Option<u64>)>,
    pub payload_bit_lengths: Vec<u32>,
    latest_eye_angles_by_entity: FxHashMap<i32, [Option<(u64, u32)>; 3]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CrossFieldRole {
    None,
    EyeAngles,
    PredictedFromEyeAngles,
}

impl CrossFieldRole {
    fn of(field: &str) -> Self {
        match field {
            "m_angEyeAngles" => CrossFieldRole::EyeAngles,
            "m_angClientCamera" => CrossFieldRole::PredictedFromEyeAngles,
            _ => CrossFieldRole::None,
        }
    }
}

#[derive(Default)]
pub struct ComponentValues {
    cross_field_source_and_width: [Option<(u64, u32)>; 3],
    seen_with_width: [Option<(u64, u32)>; 3],
}

impl ComponentValues {
    fn cross_field_prediction(&self, comp: u16, bits: u32) -> Option<u64> {
        let (x, w) = (*self.cross_field_source_and_width.get(usize::from(comp))?)?;
        let shifted = match bits >= w {
            true => x.checked_shl(bits - w).unwrap_or(0),
            false => x.checked_shr(w - bits).unwrap_or(0),
        };
        Some(shifted & super::bits::mask(bits))
    }

    fn read<I: BitIo + ?Sized>(
        &mut self,
        io: &mut I,
        site: Site,
        comp: u16,
        bits: u32,
    ) -> Result<u64, WalkError> {
        let site = Site {
            cross_field_prediction: self.cross_field_prediction(comp, bits),
            ..site
        };
        let v = io.bits(site, bits)?;
        if let Some(seen) = self.seen_with_width.get_mut(usize::from(comp)) {
            *seen = Some((v, bits));
        }
        Ok(v)
    }
}

impl WalkState {
    pub fn schema_changed(&mut self) {
        self.value_group_and_role_by_class_and_path.clear();
    }

    fn intern(&mut self, name: String) -> u32 {
        let groups = &mut self.group_by_name_in_first_appearance_order;
        let next = FIRST_INTERNED + groups.len() as u32;
        *groups.entry(name).or_insert(next)
    }

    pub fn group_name(&self, group: u32) -> Option<&str> {
        self.group_by_name_in_first_appearance_order
            .iter()
            .find(|&(_, &g)| g == group)
            .map(|(name, _)| name.as_str())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Live {
    class_id: i32,
    serial: u64,
}

pub fn walk_packet_entities<I: BitIo + ?Sized>(
    io: &mut I,
    state: &mut WalkState,
    schema: &Schema<'_>,
    msg: &PacketEntities,
) -> Result<(), WalkError> {
    let limits = DecodeLimits::default();
    let updates = usize::try_from(msg.updated_entries).map_err(|_| WalkError::BadHeader)?;
    if updates > limits.max_packet_entity_updates() {
        return Err(WalkError::LimitExceeded);
    }
    let mut index: i64 = -1;
    let mut classes = ClassesMet::default();
    state.payload_bit_lengths.clear();
    for _ in 0..updates {
        index += i64::from(io.ubitvar(Site::new(Fixed::IndexDelta as u32, 0))?) + 1;
        if !(0..=MAX_ENTITY_INDEX).contains(&index) {
            return Err(WalkError::BadHeader);
        }
        let slot = index as usize;
        if state.live_entity_by_slot.len() <= slot {
            state.live_entity_by_slot.resize(slot + 1, None);
            state.new_entities_by_slot.resize(slot + 1, 0);
        }
        let cmd = io.bits(Site::new(Fixed::Command as u32, 0), 2)?;
        match (cmd & CMD_LEAVE != 0, cmd & CMD_CREATE_DELETE != 0) {
            (false, true) => {
                let class_bits = schema.classes.bits() as u32;
                let class_id = io.bits(Site::new(Fixed::CreateClass as u32, 0), class_bits)? as i32;
                let serial = io.bits(Site::new(Fixed::CreateSerial as u32, 0), SERIAL_BITS)?;
                io.uvarint(Site::new(Fixed::CreateExtra as u32, 0), 5)?;
                let live = Live { class_id, serial };
                if state.live_entity_by_slot[slot] != Some(live) {
                    state.new_entities_by_slot[slot] =
                        state.new_entities_by_slot[slot].wrapping_add(1);
                }
                let start = io.position();
                let class = classes.of(class_id, schema, state)?;
                walk_update(io, state, class, slot_and_generation(state, slot))?;
                state
                    .payload_bit_lengths
                    .push((io.position() - start) as u32);
                state.live_entity_by_slot[slot] = Some(live);
            }
            (false, false) => {
                let hidden = msg.has_pvs_vis_bits > 0
                    && io.bits(Site::new(Fixed::PvsBits as u32, 0), 2)? & 1 != 0;
                if !hidden {
                    let class_id = state.live_entity_by_slot[slot]
                        .ok_or(WalkError::UnknownEntity)?
                        .class_id;
                    let start = io.position();
                    let class = classes.of(class_id, schema, state)?;
                    walk_update(io, state, class, slot_and_generation(state, slot))?;
                    state
                        .payload_bit_lengths
                        .push((io.position() - start) as u32);
                }
            }
            (true, true) => state.live_entity_by_slot[slot] = None,
            (true, false) => {}
        }
    }
    io.trailer(Site::new(Fixed::Trailer as u32, 0))
}

fn slot_and_generation(state: &WalkState, slot: usize) -> i32 {
    let generation = state.new_entities_by_slot[slot] & 0x1_ffff;
    (slot as u32 | generation << ENTITY_INDEX_BITS) as i32
}

const PARTS_PER_PATH_OP: u16 = 64;

#[derive(Clone, Copy)]
struct Class<'a> {
    id: i32,
    name: &'a str,
    serializer: &'a Serializer,
    path_group: u32,
}

const CLASSES_REMEMBERED: usize = 64;

struct ClassesMet<'a> {
    by_id_modulo: [Option<Class<'a>>; CLASSES_REMEMBERED],
}

impl Default for ClassesMet<'_> {
    fn default() -> Self {
        Self {
            by_id_modulo: [None; CLASSES_REMEMBERED],
        }
    }
}

impl<'a> ClassesMet<'a> {
    fn of(
        &mut self,
        id: i32,
        schema: &Schema<'a>,
        state: &mut WalkState,
    ) -> Result<Class<'a>, WalkError> {
        let slot = id.rem_euclid(CLASSES_REMEMBERED as i32) as usize;
        if let Some(class) = self.by_id_modulo[slot].filter(|class| class.id == id) {
            return Ok(class);
        }
        let name = schema
            .classes
            .name_by_id(id)
            .ok_or(WalkError::UnknownClass)?;
        let serializer = schema
            .serializers
            .get(name)
            .ok_or(WalkError::UnknownClass)?;
        let path_group = match state.path_op_group_by_class.get(&id) {
            Some(&group) => group,
            None => {
                let group = state.intern(format!("{name}/paths"));
                state.path_op_group_by_class.insert(id, group);
                group
            }
        };
        let class = Class {
            id,
            name,
            serializer,
            path_group,
        };
        self.by_id_modulo[slot] = Some(class);
        Ok(class)
    }
}

fn walk_update<I: BitIo + ?Sized>(
    io: &mut I,
    state: &mut WalkState,
    class: Class<'_>,
    ent: i32,
) -> Result<(), WalkError> {
    let Class {
        id: class_id,
        name,
        serializer,
        path_group,
    } = class;
    let op_site = Site {
        ent,
        ..Site::new(path_group, 0)
    };
    let max_paths = DecodeLimits::default().max_field_paths();
    let mut paths = std::mem::take(&mut state.reused_path_buffer);
    paths.clear();
    let mut fp = FieldPath::default();
    let mut preceding_path = fp.try_pack().unwrap_or(u64::MAX);
    let walked = loop {
        let op_site = Site {
            stored_per_series: true,
            is_field_value: false,
            slot: preceding_path,
            ..op_site
        };
        let op = match io.field_op(op_site) {
            Ok(op) => op,
            Err(e) => break Err(e),
        };
        if op == path::FINISH {
            break Ok(());
        }
        let arg_site = op_site.with_part(1 + PARTS_PER_PATH_OP * op as u16);
        if let Err(e) = path::apply(op, &mut fp, io, arg_site) {
            break Err(e);
        }
        if fp.data[0] < 0 {
            break Err(WalkError::BadFieldPath);
        }
        if paths.len() >= max_paths {
            break Err(WalkError::LimitExceeded);
        }
        let packed = fp.try_pack();
        paths.push((fp, packed));
        preceding_path = packed.unwrap_or(u64::MAX);
    };
    let result = walked.and_then(|()| {
        paths.iter().try_for_each(|(fp, packed)| {
            let key = packed.ok_or(WalkError::BadFieldPath)?;
            let field = resolve_field_path(serializer, fp)?;
            let (group, role) = match state
                .value_group_and_role_by_class_and_path
                .get(&(class_id, key))
            {
                Some(&known) => known,
                None => {
                    let field = field_name_with_array_indices_as_hash(serializer, key)?;
                    let group = state.intern(format!("{name}.{field}"));
                    let known = (group, CrossFieldRole::of(&field));
                    state
                        .value_group_and_role_by_class_and_path
                        .insert((class_id, key), known);
                    known
                }
            };
            let site = Site {
                group,
                part: 0,
                ent,
                slot: key,
                is_field_value: true,
                stored_per_series: true,
                width: NOT_A_NUMBER_WIDTH,
                num: Num::ModularUint,
                cross_field_prediction: None,
            };
            let decoder = &field.metadata.decoder;
            if role == CrossFieldRole::None {
                return walk_value(io, decoder, site, 0, &mut ComponentValues::default());
            }
            let eyes = state.latest_eye_angles_by_entity.entry(ent).or_default();
            let mut values = ComponentValues::default();
            if role == CrossFieldRole::PredictedFromEyeAngles {
                values.cross_field_source_and_width = *eyes;
            }
            walk_value(io, decoder, site, 0, &mut values)?;
            if role == CrossFieldRole::EyeAngles {
                *eyes = values.seen_with_width;
            }
            Ok(())
        })
    });
    state.reused_path_buffer = paths;
    result
}

fn resolve_field_path<'a>(
    serializer: &'a Serializer,
    fp: &FieldPath,
) -> Result<&'a SerializerField, WalkError> {
    let mut field: &SerializerField = serializer
        .fields
        .get(fp.get(0))
        .ok_or(WalkError::BadFieldPath)?;
    for i in 1..=fp.last {
        let next = match (field.is_dynamic_array(), field.field_serializer.as_ref()) {
            (true, Some(fs)) => fs.fields.first(),
            (false, Some(fs)) => fs.fields.get(fp.get(i)),
            (_, None) => break,
        };
        field = next.ok_or(WalkError::BadFieldPath)?;
    }
    Ok(field)
}

fn field_name_with_array_indices_as_hash(
    serializer: &Serializer,
    key: u64,
) -> Result<String, WalkError> {
    let full = serializer
        .field_name_for_key(key)
        .ok_or(WalkError::BadFieldPath)?;
    let parts: Vec<&str> = full
        .split('.')
        .map(|p| match p.bytes().all(|b| b.is_ascii_digit()) {
            true => "#",
            false => p,
        })
        .collect();
    Ok(parts.join("."))
}

mod role {
    pub const COORD_HAS_INT: u16 = 0;
    pub const COORD_HAS_FRAC: u16 = 1;
    pub const COORD_SIGN: u16 = 2;
    pub const COORD_INT: u16 = 3;
    pub const COORD_FRAC: u16 = 4;
    pub const PRESENT: u16 = 5;
    pub const NORMAL_SIGN: u16 = 6;
    pub const NORMAL_FRAC: u16 = 7;
    pub const QUANT_VALUE: u16 = 8;
    pub const LENGTH: u16 = 9;
    pub const BYTE: u16 = 10;
    pub const POLY_TYPE: u16 = 11;
    pub const Z_SIGN: u16 = 12;
}

const PARTS_PER_COMPONENT: u16 = 16;

fn at(site: Site, comp: u16, role: u16) -> Site {
    site.with_part(PARTS_PER_COMPONENT * comp + role)
}

fn walk_coord<I: BitIo + ?Sized>(io: &mut I, site: Site, comp: u16) -> Result<(), WalkError> {
    let has_int = io.bits(at(site, comp, role::COORD_HAS_INT), 1)? == 1;
    let has_frac = io.bits(at(site, comp, role::COORD_HAS_FRAC), 1)? == 1;
    if has_int || has_frac {
        io.bits(at(site, comp, role::COORD_SIGN), 1)?;
    }
    if has_int {
        io.bits(at(site, comp, role::COORD_INT), 14)?;
    }
    if has_frac {
        io.bits(at(site, comp, role::COORD_FRAC), 5)?;
    }
    Ok(())
}

fn walk_normal<I: BitIo + ?Sized>(io: &mut I, site: Site, comp: u16) -> Result<(), WalkError> {
    io.bits(at(site, comp, role::NORMAL_SIGN), 1)?;
    io.bits(at(site, comp, role::NORMAL_FRAC), 11)?;
    Ok(())
}

fn walk_bytes<I: BitIo + ?Sized>(io: &mut I, site: Site, n: u64) -> Result<(), WalkError> {
    (0..n).try_for_each(|_| io.bits(at(site, 0, role::BYTE), 8).map(drop))
}

pub fn walk_value<I: BitIo + ?Sized>(
    io: &mut I,
    decoder: &Decoder,
    site: Site,
    comp: u16,
    values: &mut ComponentValues,
) -> Result<(), WalkError> {
    let limits = DecodeLimits::default();
    let plain = at(site, comp, 0);
    match decoder {
        Decoder::Bool => io.bits(plain, 1).map(drop),
        Decoder::I64 => io
            .uvarint(
                Site {
                    num: Num::ZigzagSigned,
                    ..plain
                },
                10,
            )
            .map(drop),
        Decoder::U64 | Decoder::Default => io.uvarint(plain, 10).map(drop),
        Decoder::I64Fixed8 | Decoder::U64Fixed8 => io.bits(plain, 8).map(drop),
        Decoder::U64Fixed64 => io.bits(plain, 64).map(drop),
        Decoder::F32NoScale => values
            .read(
                io,
                Site {
                    num: Num::F32Bits,
                    ..plain
                },
                comp,
                32,
            )
            .map(drop),
        Decoder::F32SimulationTime | Decoder::Ammo => io.uvarint(plain, 5).map(drop),
        Decoder::F32Coord => walk_coord(io, site, comp),
        Decoder::F32Normal => walk_normal(io, site, comp),
        Decoder::F32Quantized(qf) => {
            for flag in 0..qf.flag_count() {
                if io.bits(at(site, comp, flag as u16), 1)? == 1 {
                    return Ok(());
                }
            }
            values
                .read(io, at(site, comp, role::QUANT_VALUE), comp, qf.bit_count())
                .map(drop)
        }
        Decoder::String => {
            let max = limits.max_field_string_bytes();
            let mut len = 0;
            while io.bits(at(site, 0, role::BYTE), 8)? != 0 {
                len += 1;
                if len > max {
                    return Err(WalkError::LimitExceeded);
                }
            }
            Ok(())
        }
        Decoder::BinaryBlock => {
            let n = io.uvarint(at(site, 0, role::LENGTH), 5)?;
            if n > limits.max_field_string_bytes() as u64 {
                return Err(WalkError::LimitExceeded);
            }
            walk_bytes(io, site, n)
        }
        Decoder::Vector2(inner) => (0..2).try_for_each(|c| walk_value(io, inner, site, c, values)),
        Decoder::Vector3(inner) => (0..3).try_for_each(|c| walk_value(io, inner, site, c, values)),
        Decoder::Vector4(inner) => (0..4).try_for_each(|c| walk_value(io, inner, site, c, values)),
        Decoder::FloatVecN { count, inner } => {
            let count = u16::try_from(*count)
                .ok()
                .filter(|&c| c < 0x800)
                .ok_or(WalkError::UnsupportedDecoder)?;
            (0..count).try_for_each(|c| walk_value(io, inner, site, c, values))
        }
        Decoder::Vector3Normal => {
            let has_x = io.bits(at(site, 0, role::PRESENT), 1)? == 1;
            let has_y = io.bits(at(site, 1, role::PRESENT), 1)? == 1;
            if has_x {
                walk_normal(io, site, 0)?;
            }
            if has_y {
                walk_normal(io, site, 1)?;
            }
            io.bits(at(site, 2, role::Z_SIGN), 1).map(drop)
        }
        Decoder::Poly => {
            io.bits(plain, 1)?;
            io.ubitvar(at(site, 0, role::POLY_TYPE)).map(drop)
        }
        Decoder::QAnglePrecise | Decoder::QAnglePreciseRaw => {
            let present: Vec<bool> = (0..3)
                .map(|c| io.bits(at(site, c, role::PRESENT), 1).map(|b| b == 1))
                .collect::<Result<_, _>>()?;
            (0..3u16)
                .filter(|&c| present[usize::from(c)])
                .try_for_each(|c| values.read(io, at(site, c, 0), c, 20).map(drop))
        }
        Decoder::QAnglePitchYaw { bit_count } => (0..2).try_for_each(|c| {
            values
                .read(io, at(site, c, 0), c, *bit_count as u32)
                .map(drop)
        }),
        Decoder::QAngleBitCount { bit_count } => (0..3).try_for_each(|c| {
            values
                .read(io, at(site, c, 0), c, *bit_count as u32)
                .map(drop)
        }),
        Decoder::QAngleCoord => {
            let present: Vec<bool> = (0..3)
                .map(|c| io.bits(at(site, c, role::PRESENT), 1).map(|b| b == 1))
                .collect::<Result<_, _>>()?;
            (0..3u16)
                .filter(|&c| present[usize::from(c)])
                .try_for_each(|c| walk_coord(io, site, c))
        }
        _ => Err(WalkError::UnsupportedDecoder),
    }
}
