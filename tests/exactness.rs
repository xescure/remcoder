mod synthetic;

use std::collections::BTreeSet;

use pbdems2::DecodeLimits;
use remcoder::archive::{PackOptions, Packed, Profile, pack, unpack};
use remcoder::backend::{self, Encoder};
use remcoder::codec::{FrameCodec, Level, RawCodec};
use remcoder::columns::{
    ColumnKey, ColumnReader, ColumnStore, ColumnWriter, Columns, IntBytes, IntLayout, JoinError,
    Layer, SplitError,
};
use remcoder::container::{self, Command};
use remcoder::entity::bits::{BitIo, BitWriter, Sink, Site, Split};
use remcoder::entity::{Entities, WalkError};
use remcoder::messages::keys::Kind;
use remcoder::messages::wire::{Field, Value, put_field};
use remcoder::messages::{MessageCodec, RawEntityData, bits, describe};
use remcoder::snappy::{self, Unwrapped};
use remcoder::varint;

struct Xorshift(u64);

impl Xorshift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn value(&mut self) -> u64 {
        const EDGES: [u64; 12] = [
            0,
            1,
            0x7f,
            0x80,
            0xff,
            0x100,
            0xffff,
            0x1_0000,
            0xffff_ffff,
            0x1_0000_0000,
            u64::MAX - 1,
            u64::MAX,
        ];
        match self.below(3) {
            0 => EDGES[self.below(EDGES.len() as u64) as usize],
            _ => {
                let width = self.below(65) as u32;
                self.next().checked_shr(64 - width).unwrap_or(0)
            }
        }
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }

    fn bytes_below(&mut self, len: u64) -> Vec<u8> {
        let len = self.below(len) as usize;
        self.bytes(len)
    }
}

#[test]
fn every_u64_written_as_a_varint_reads_back_and_no_longer_form_of_it_is_accepted() {
    let mut rng = Xorshift(0x1234_5678_9abc_def1);
    for _ in 0..100_000 {
        let v = rng.value();
        let mut b = Vec::new();
        varint::write(&mut b, v);
        assert_eq!(b.len(), varint::len(v));
        let mut at = 0;
        assert_eq!(varint::read(&b, &mut at), Some(v));
        assert_eq!(at, b.len());
        let mut padded = b.clone();
        let last = padded.len() - 1;
        padded[last] |= 0x80;
        padded.push(0);
        assert_eq!(varint::read(&padded, &mut 0), None, "{v} padded");
    }
}

fn values(rng: &mut Xorshift, n: usize, width_bytes: Option<u32>) -> Vec<u64> {
    (0..n)
        .map(|_| match width_bytes {
            Some(8) | None => rng.value(),
            Some(w) => rng.value() & ((1u64 << (8 * w)) - 1),
        })
        .collect()
}

#[test]
fn int_bytes_give_back_every_value_in_order_in_every_layout() {
    let mut rng = Xorshift(0x0bad_cafe_f00d_0001);
    for round in 0..2_000 {
        let n = rng.below(40) as usize;
        let varints = values(&mut rng, n, None);
        let ints: IntBytes = varints.iter().copied().collect();
        assert_eq!(ints.len(), n);
        assert_eq!(ints.iter().collect::<Vec<_>>(), varints, "round {round}");
        assert_eq!(ints.largest(), varints.iter().copied().max().unwrap_or(0));
        let reread = IntBytes::from_bytes(IntLayout::Varint, ints.as_bytes().to_vec()).unwrap();
        assert_eq!(reread.iter().collect::<Vec<_>>(), varints);
        for width in [1u32, 2, 4, 8] {
            let fixed = values(&mut rng, n, Some(width));
            let le: Vec<u8> = fixed
                .iter()
                .flat_map(|v| v.to_le_bytes().into_iter().take(width as usize))
                .collect();
            let mut ints = IntBytes::from_bytes(IntLayout::Fixed(width as usize), le).unwrap();
            assert_eq!(ints.iter().collect::<Vec<_>>(), fixed, "width {width}");
            let more = rng.value();
            ints.push(more);
            let mut expected = fixed.clone();
            expected.push(more);
            assert_eq!(ints.iter().collect::<Vec<_>>(), expected);
            assert_eq!(ints.layout(), IntLayout::Varint);
        }
    }
    assert!(IntBytes::from_bytes(IntLayout::Fixed(3), vec![0; 3]).is_none());
    assert!(IntBytes::from_bytes(IntLayout::Fixed(4), vec![0; 5]).is_none());
    assert!(IntBytes::from_bytes(IntLayout::Varint, vec![0x81, 0x00]).is_none());
}

const ENCODERS: [Encoder; 3] = [Encoder::Zstd9Grouped, Encoder::Lzma6, Encoder::LzmaExtreme];

enum Op {
    Int(ColumnKey, u64),
    Bytes(ColumnKey, Vec<u8>),
}

fn random_ops(rng: &mut Xorshift) -> Vec<Op> {
    let keys: Vec<ColumnKey> = (0..rng.below(12) + 1)
        .map(|_| {
            let layer = Layer::ALL[rng.below(5) as usize];
            ColumnKey::new(layer, rng.value())
        })
        .collect();
    let holds_bytes = |key: &ColumnKey| key.id % 2 == 1;
    (0..rng.below(300))
        .map(|_| {
            let key = keys[rng.below(keys.len() as u64) as usize];
            match holds_bytes(&key) {
                true => {
                    let len = match rng.below(4) {
                        0 => 0,
                        _ => rng.below(70) as usize,
                    };
                    Op::Bytes(key, rng.bytes(len))
                }
                false => Op::Int(key, rng.value()),
            }
        })
        .collect()
}

fn store_of(ops: &[Op]) -> ColumnStore {
    let mut store = ColumnStore::default();
    for op in ops {
        match op {
            Op::Int(key, v) => store.push_int(*key, *v).unwrap(),
            Op::Bytes(key, b) => store.push_bytes(*key, b).unwrap(),
        }
    }
    store
}

fn read_back(store: &ColumnStore, ops: &[Op]) {
    let mut reader = ColumnReader::stored(store);
    for op in ops {
        match op {
            Op::Int(key, v) => assert_eq!(reader.int(*key).unwrap(), *v),
            Op::Bytes(key, b) => assert_eq!(reader.bytes(*key, b.len()).unwrap(), &b[..]),
        }
    }
    reader.finish().unwrap();
}

#[test]
fn every_back_end_gives_back_every_value_and_length_of_every_column_including_empty_ones() {
    let mut rng = Xorshift(0x5eed_0000_0000_0042);
    for _ in 0..60 {
        let ops = random_ops(&mut rng);
        let store = store_of(&ops);
        read_back(&store, &ops);
        for encoder in ENCODERS {
            let mut section = Vec::new();
            backend::encode(&store, encoder, &mut section).unwrap();
            let decoded = backend::decode(encoder.method(), &section).unwrap();
            read_back(&decoded, &ops);
        }
    }
}

#[test]
fn grouped_back_end_gives_back_columns_that_end_exactly_at_or_just_past_the_group_size() {
    const GROUP: usize = 32 << 20;
    let pattern = |len: usize, seed: u8| -> Vec<u8> {
        (0..len)
            .map(|i| {
                if i % 4099 == 0 {
                    seed ^ (i >> 12) as u8
                } else {
                    0
                }
            })
            .collect()
    };
    for sizes in [
        vec![GROUP],
        vec![GROUP + 1],
        vec![GROUP / 2, GROUP / 2],
        vec![GROUP / 2, GROUP / 2 + 1],
        vec![1, GROUP - 1, 1],
        vec![GROUP - 1, 1, GROUP],
    ] {
        let ops: Vec<Op> = sizes
            .iter()
            .enumerate()
            .map(|(i, &len)| {
                Op::Bytes(
                    ColumnKey::new(Layer::Raw, 2 * i as u64 + 1),
                    pattern(len, i as u8),
                )
            })
            .collect();
        let store = store_of(&ops);
        let mut section = Vec::new();
        backend::encode(&store, Encoder::Zstd9Grouped, &mut section).unwrap();
        let decoded = backend::decode(Encoder::Zstd9Grouped.method(), &section).unwrap();
        read_back(&decoded, &ops);
    }
}

fn literal(out: &mut Vec<u8>, raw: &mut Vec<u8>, bytes: &[u8], with_extra_length_byte: bool) {
    let n = bytes.len() - 1;
    match (n < 60, with_extra_length_byte || n >= 60) {
        (_, false) => out.push((n as u8) << 2),
        (_, true) if n < 256 => out.extend([60 << 2, n as u8]),
        _ => out.extend([61 << 2, n as u8, (n >> 8) as u8]),
    }
    out.extend_from_slice(bytes);
    raw.extend_from_slice(bytes);
}

fn copy(out: &mut Vec<u8>, raw: &mut Vec<u8>, offset: usize, len: usize, form: u64) {
    match form {
        1 if (4..12).contains(&len) && offset < 2048 => {
            out.push(1 | ((len - 4) as u8) << 2 | ((offset >> 8) as u8) << 5);
            out.push(offset as u8);
        }
        2 => {
            out.push(2 | ((len - 1) as u8) << 2);
            out.extend((offset as u16).to_le_bytes());
        }
        _ => {
            out.push(3 | ((len - 1) as u8) << 2);
            out.extend((offset as u32).to_le_bytes());
        }
    }
    let from = raw.len() - offset;
    for i in 0..len {
        raw.push(raw[from + i]);
    }
}

fn snappy_stream_in_unusual_forms(rng: &mut Xorshift) -> (Vec<u8>, Vec<u8>) {
    let mut elements = Vec::new();
    let mut raw = Vec::new();
    for _ in 0..rng.below(30) {
        match rng.below(3) {
            0 if !raw.is_empty() => {
                let offset = 1 + rng.below(raw.len().min(65_535) as u64) as usize;
                let len = 1 + rng.below(64) as usize;
                copy(&mut elements, &mut raw, offset, len, rng.below(3) + 1);
            }
            _ => {
                let len = 1 + rng.below(80) as usize;
                let bytes = rng.bytes(len);
                literal(&mut elements, &mut raw, &bytes, rng.below(2) == 0);
            }
        }
    }
    let mut comp = Vec::new();
    varint::write(&mut comp, raw.len() as u64);
    if rng.below(4) == 0 {
        let last = comp.len() - 1;
        comp[last] |= 0x80;
        comp.push(0);
    }
    comp.extend(elements);
    (comp, raw)
}

fn rebuilt_from_what_unwrap_keeps(comp: &[u8]) -> Vec<u8> {
    match snappy::unwrap(comp) {
        Unwrapped::Recompressed(raw) => {
            let mut again = Vec::new();
            snappy::compress(&raw, &mut again);
            again
        }
        Unwrapped::SideInfo(raw, side) => {
            let mut columns = Columns::default();
            side.write(&mut columns).unwrap();
            let mut reader = ColumnReader::new(&columns);
            let rebuilt = snappy::rewrap(&raw, &mut reader).unwrap();
            reader.finish().unwrap();
            rebuilt
        }
        Unwrapped::KeptRaw(kept) => kept.to_vec(),
    }
}

#[test]
fn every_snappy_stream_whether_canonical_unusual_or_damaged_is_given_back_exactly() {
    let mut rng = Xorshift(0xfeed_beef_0bad_f00d);
    for round in 0..3_000 {
        let raw = rng.bytes_below(400);
        let mut ours = Vec::new();
        snappy::compress(&raw, &mut ours);
        assert_eq!(snappy::unwrap(&ours), Unwrapped::Recompressed(raw));
        let (unusual, unusual_raw) = snappy_stream_in_unusual_forms(&mut rng);
        assert_eq!(
            snap::raw::Decoder::new().decompress_vec(&unusual).ok(),
            Some(unusual_raw)
        );
        for comp in [ours, unusual] {
            assert_eq!(rebuilt_from_what_unwrap_keeps(&comp), comp, "round {round}");
            let mut damaged = comp.clone();
            if !damaged.is_empty() {
                let at = rng.below(damaged.len() as u64) as usize;
                damaged[at] ^= 1 << rng.below(8);
            }
            damaged.truncate(rng.below(damaged.len() as u64 + 1) as usize);
            assert_eq!(rebuilt_from_what_unwrap_keeps(&damaged), damaged);
        }
    }
}

#[test]
fn container_walk_and_frame_writer_give_back_every_file_byte_for_byte() {
    let mut rng = Xorshift(0xc0ff_ee00_1234_5678);
    for _ in 0..2_000 {
        let mut file = container::MAGIC.to_vec();
        file.extend(rng.bytes(8));
        for _ in 0..rng.below(6) {
            let body = rng.bytes_below(30);
            container::write_frame(
                &mut file,
                Command(rng.value() as u32),
                rng.value() as u32,
                &body,
            );
        }
        file.extend(rng.bytes_below(12));
        file.truncate(rng.below(file.len() as u64 + 1) as usize);
        let walk = container::walk(&file);
        let mut again = walk.header.to_vec();
        for frame in &walk.frames {
            container::write_frame(&mut again, frame.command, frame.tick, frame.body);
        }
        again.extend_from_slice(walk.tail);
        assert_eq!(again, file);
    }
}

const SNAPPY_BIT: u32 = 64;
const PACKET: u32 = 7;
const SIGNON_PACKET: u32 = 8;
const SEND_TABLES: u32 = 4;
const CLASS_INFO: u32 = 5;
const NET_TICK: u32 = 4;
const CREATE_STRING_TABLE: u32 = 44;
const UPDATE_STRING_TABLE: u32 = 45;
const CLEAR_ALL_STRING_TABLES: u32 = 51;
const PACKET_ENTITIES: u32 = 55;
const USER_COMMANDS: u32 = 76;
const SOUND_EVENT: u32 = 208;
const PARTICIPANT_SOUND_EVENT: u32 = 340;

fn field(out: &mut Vec<u8>, number: u32, value: Value<'_>) {
    put_field(out, &Field { number, value });
}

fn message(fields: &[(u32, Value<'_>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for &(number, value) in fields {
        field(&mut out, number, value);
    }
    out
}

fn packet_body(messages: Vec<(u32, Vec<u8>)>, tail_bits: usize, tail: &[u8]) -> Vec<u8> {
    message(&[(3, Value::Len(&bits::write(messages, tail_bits, tail)))])
}

fn replay(frames: &[(u32, u32, Vec<u8>)]) -> Vec<u8> {
    let mut file = container::MAGIC.to_vec();
    file.extend([0x4e, 0x16, 0xa2, 0x03, 0x49, 0x16, 0xa2, 0x03]);
    for (command, tick, body) in frames {
        match command & SNAPPY_BIT {
            0 => container::write_frame(&mut file, Command(*command), *tick, body),
            _ => {
                let mut comp = Vec::new();
                snappy::compress(body, &mut comp);
                container::write_frame(&mut file, Command(*command), *tick, &comp);
            }
        }
    }
    file
}

fn restores_exactly_with_verify_off_at_every_level_and_profile(file: &[u8]) {
    for level in Level::ALL {
        for profile in Profile::ALL {
            let options = PackOptions {
                level,
                profile,
                verify: false,
                ..PackOptions::default()
            };
            let Packed { archive, report } = pack(file, &options).unwrap();
            assert_eq!(report.level, level, "{level:?} {profile:?} stepped down");
            let restored = unpack(&archive);
            assert!(
                restored.as_deref().ok() == Some(file),
                "{level:?} {profile:?}: {:?}",
                restored.err()
            );
        }
    }
}

fn frames_split_one_by_one_and_joined_by_a_fresh_codec<C: FrameCodec>(
    frames: &[(u32, u32, Vec<u8>)],
    split_with: &mut C,
    join_with: &mut C,
) -> Columns {
    let mut columns = Columns::default();
    let mut refused = Vec::new();
    for (command, tick, body) in frames {
        let mut frame_columns = Columns::default();
        match split_with.split(*command & !SNAPPY_BIT, *tick, body, &mut frame_columns) {
            Ok(()) => {
                refused.push(false);
                columns.append(frame_columns).unwrap();
            }
            Err(_) => refused.push(true),
        }
    }
    assert!(
        !refused.contains(&true),
        "the message codec refused a frame"
    );
    split_with.finish(&mut columns).unwrap();
    let mut reader = ColumnReader::new(&columns);
    for ((command, tick, body), refused) in frames.iter().zip(refused) {
        if !refused {
            let joined = join_with
                .join(*command & !SNAPPY_BIT, *tick, &mut reader)
                .unwrap();
            assert_eq!(&joined, body, "frame {command} at tick {tick}");
        }
    }
    reader.finish().unwrap();
    columns
}

fn every_codec_gives_back_every_frame(frames: &[(u32, u32, Vec<u8>)]) -> BTreeSet<Kind> {
    frames_split_one_by_one_and_joined_by_a_fresh_codec(
        frames,
        &mut MessageCodec::new(RawEntityData),
        &mut MessageCodec::new(RawEntityData),
    );
    let columns = frames_split_one_by_one_and_joined_by_a_fresh_codec(
        frames,
        &mut MessageCodec::new(Entities::new()),
        &mut MessageCodec::new(Entities::new()),
    );
    restores_exactly_with_verify_off_at_every_level_and_profile(&replay(frames));
    columns
        .0
        .keys()
        .filter_map(|&key| describe(key)?.kind)
        .collect()
}

fn holds(kinds: &BTreeSet<Kind>, wanted: &[Kind]) -> bool {
    wanted.iter().all(|kind| kinds.contains(kind))
}

fn in_packets(kind: u32, payloads: &[(&str, Vec<u8>)]) -> Vec<(u32, u32, Vec<u8>)> {
    payloads
        .iter()
        .enumerate()
        .map(|(i, (_, payload))| {
            let command = if i % 2 == 0 {
                PACKET | SNAPPY_BIT
            } else {
                SIGNON_PACKET
            };
            (
                command,
                i as u32 * 3,
                packet_body(vec![(kind, payload.clone())], 0, &[]),
            )
        })
        .collect()
}

fn non_canonical_protobuf() -> Vec<(&'static str, Vec<u8>)> {
    let mut ten_byte_varint_with_bits_beyond_64 = vec![0x08];
    ten_byte_varint_with_bits_beyond_64.extend([0xff; 9]);
    ten_byte_varint_with_bits_beyond_64.push(0x7f);
    let mut largest_varint = vec![0x08];
    largest_varint.extend([0xff; 9]);
    largest_varint.push(0x01);
    let mut largest_field_number = Vec::new();
    field(&mut largest_field_number, u32::MAX >> 3, Value::Varint(5));
    let mut field_number_past_32_bits = Vec::new();
    varint::write(&mut field_number_past_32_bits, 1u64 << 35);
    field_number_past_32_bits.push(1);
    vec![
        ("value varint one byte too long", vec![0x08, 0x81, 0x00]),
        ("value varint zero in two bytes", vec![0x08, 0x80, 0x00]),
        ("tag varint one byte too long", vec![0x88, 0x00, 0x05]),
        (
            "length varint one byte too long",
            vec![0x12, 0x82, 0x00, b'a', b'b'],
        ),
        (
            "varint with bits beyond 64",
            ten_byte_varint_with_bits_beyond_64,
        ),
        ("largest varint", largest_varint),
        ("field number zero", vec![0x00, 0x01]),
        ("largest field number", largest_field_number),
        ("field number past 32 bits", field_number_past_32_bits),
        ("group start wire type", vec![0x0b, 0x0c]),
        ("group end wire type", vec![0x0c]),
        ("wire type six", vec![0x0e, 0x00]),
        ("wire type seven with no payload", vec![0x0f, 0x08, 0x01]),
        ("length past the end", vec![0x12, 0x05, b'a']),
        ("fixed32 cut off", vec![0x1d, 1, 2, 3]),
        ("fixed64 cut off", vec![0x21, 1, 2, 3, 4, 5, 6, 7]),
        ("varint cut off", vec![0x08, 0x80]),
        ("tag cut off", vec![0x80]),
        ("empty payload", vec![]),
        (
            "repeated scalar field",
            message(&[(1, Value::Varint(9)), (1, Value::Varint(9))]),
        ),
        (
            "fields out of order",
            message(&[
                (3, Value::Varint(1)),
                (1, Value::Varint(2)),
                (2, Value::Varint(3)),
            ]),
        ),
        (
            "same field with three wire types",
            message(&[
                (1, Value::Varint(1)),
                (1, Value::Fixed32(2)),
                (1, Value::Len(b"x")),
                (1, Value::Fixed64(3)),
            ]),
        ),
        ("zero length field", message(&[(2, Value::Len(&[]))])),
        (
            "NaN payload and negative zero",
            message(&[
                (4, Value::Fixed32(0x7fc0_0001)),
                (4, Value::Fixed32(0x8000_0000)),
                (5, Value::Fixed64(0xfff8_0000_0000_0001)),
            ]),
        ),
        (
            "unknown fields",
            message(&[(1000, Value::Len(b"zz")), (77, Value::Varint(u64::MAX))]),
        ),
        ("trailing byte after the last field", vec![0x08, 0x01, 0x80]),
    ]
}

#[test]
fn every_non_canonical_protobuf_form_in_a_message_is_split_exactly_or_stored_raw() {
    for kind in [
        NET_TICK,
        PACKET_ENTITIES,
        USER_COMMANDS,
        SOUND_EVENT,
        9999,
        0x8000,
    ] {
        let kinds =
            every_codec_gives_back_every_frame(&in_packets(kind, &non_canonical_protobuf()));
        assert!(
            holds(
                &kinds,
                &[
                    Kind::Raw,
                    Kind::Varint,
                    Kind::Fixed32,
                    Kind::Fixed64,
                    Kind::Bytes
                ]
            ),
            "{kind}: {kinds:?}"
        );
    }
}

#[test]
fn every_non_canonical_protobuf_form_in_a_frame_body_is_split_exactly_or_stored_raw() {
    for command in [
        1,
        2,
        PACKET,
        13,
        SEND_TABLES,
        CLASS_INFO,
        0x7fff,
        0xffff_ffbf,
    ] {
        let frames: Vec<(u32, u32, Vec<u8>)> = non_canonical_protobuf()
            .into_iter()
            .enumerate()
            .map(|(i, (_, body))| (command | ((i as u32 % 2) * SNAPPY_BIT), i as u32, body))
            .collect();
        let kinds = every_codec_gives_back_every_frame(&frames);
        assert!(
            holds(&kinds, &[Kind::Raw, Kind::Varint, Kind::Tag]),
            "{command}: {kinds:?}"
        );
    }
}

#[test]
fn every_non_canonical_protobuf_form_nested_in_a_message_field_is_split_exactly_or_kept_as_bytes() {
    let payloads: Vec<(&str, Vec<u8>)> = non_canonical_protobuf()
        .into_iter()
        .map(|(what, inner)| {
            (
                what,
                message(&[
                    (2, Value::Varint(1)),
                    (15, Value::Len(&inner)),
                    (19, Value::Len(&inner)),
                    (1, Value::Len(&inner)),
                ]),
            )
        })
        .collect();
    for kind in [PACKET_ENTITIES, USER_COMMANDS, SOUND_EVENT] {
        every_codec_gives_back_every_frame(&in_packets(kind, &payloads));
    }
}

fn raw_packet(data: &[u8]) -> Vec<u8> {
    message(&[(3, Value::Len(data))])
}

#[test]
fn every_non_canonical_packet_form_is_split_exactly_or_stored_raw() {
    let tick = message(&[(1, Value::Varint(5))]);
    let ubitvar_kind_4_with_a_longer_selector = [0x14, 0x00, 0x00, 0x00];
    let size_one_in_two_bytes = bits::write(vec![(4, vec![])], 0, &[]);
    let mut over_long_size = size_one_in_two_bytes.clone();
    over_long_size.truncate(1);
    let frames = vec![
        (
            PACKET,
            0,
            raw_packet(&ubitvar_kind_4_with_a_longer_selector),
        ),
        (PACKET, 1, raw_packet(&[0x04, 0x40, 0x00, 0x00, 0x00])),
        (
            PACKET,
            2,
            raw_packet(&[0x04, 0xc0, 0xff, 0xff, 0xff, 0xff, 0x0f]),
        ),
        (PACKET, 3, raw_packet(&[0x04, 0xc0, 0x00])),
        (PACKET, 4, raw_packet(&[])),
        (PACKET, 5, raw_packet(&[0xff])),
        (
            PACKET,
            6,
            raw_packet(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
        ),
        (PACKET, 7, packet_body(vec![(4, tick.clone())], 7, &[0x7f])),
        (
            PACKET,
            8,
            packet_body(vec![(4, tick.clone())], 13, &[0xff, 0x1f]),
        ),
        (
            PACKET | SNAPPY_BIT,
            9,
            packet_body(
                vec![
                    (u32::MAX, tick.clone()),
                    (0x8000, tick.clone()),
                    (0x7ffe, tick.clone()),
                ],
                2,
                &[3],
            ),
        ),
        (PACKET, 10, raw_packet(&over_long_size)),
        (
            PACKET,
            11,
            raw_packet(&size_one_in_two_bytes[..size_one_in_two_bytes.len() - 1]),
        ),
        (
            PACKET,
            12,
            raw_packet(&bits::write(vec![(4, vec![0; 300])], 0, &[])[..100]),
        ),
        (
            PACKET,
            u32::MAX,
            packet_body(vec![(4, message(&[(1, Value::Varint(0))]))], 0, &[]),
        ),
        (
            PACKET,
            0,
            packet_body(vec![(4, message(&[(1, Value::Varint(u64::MAX))]))], 0, &[]),
        ),
    ];
    let kinds = every_codec_gives_back_every_frame(&frames);
    assert!(
        holds(
            &kinds,
            &[Kind::Raw, Kind::TailBits, Kind::Tail, Kind::MessageType]
        ),
        "{kinds:?}"
    );
}

fn create_table(name: &[u8], fixed_bits: Option<u64>, flags: u64, ubitvar_sizes: bool) -> Vec<u8> {
    let mut m = Vec::new();
    field(&mut m, 1, Value::Len(name));
    if let Some(bits) = fixed_bits {
        field(&mut m, 3, Value::Varint(1));
        field(&mut m, 5, Value::Varint(bits));
    }
    field(&mut m, 6, Value::Varint(flags));
    field(&mut m, 10, Value::Varint(u64::from(ubitvar_sizes)));
    m
}

fn update_table(id: u64, count: u64, data: &[u8]) -> Vec<u8> {
    message(&[
        (1, Value::Varint(id)),
        (2, Value::Varint(count)),
        (3, Value::Len(data)),
    ])
}

fn bit_string(fields: &[(u64, usize)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = 0usize;
    for &(value, n) in fields {
        for i in 0..n {
            if at.is_multiple_of(8) {
                out.push(0);
            }
            let bit = (value >> i) & 1;
            let last = out.len() - 1;
            out[last] |= (bit as u8) << (at % 8);
            at += 1;
        }
    }
    out
}

fn string_table_updates(rng: &mut Xorshift) -> Vec<(&'static str, Vec<u8>)> {
    let next_index_plain_key_no_value = |key: &[u8]| {
        let mut f = vec![(1, 1), (1, 1), (0, 1)];
        f.extend(key.iter().map(|&b| (u64::from(b), 8)));
        f.push((0, 8));
        f.push((0, 1));
        f
    };
    let mut padded = next_index_plain_key_no_value(b"ab");
    padded.push((0b101, 3));
    let jump_in_two_bytes_for_one = vec![(0, 1), (0x81, 8), (0x00, 8), (0, 1), (0, 1)];
    let fixed_value = vec![(1, 1), (0, 1), (1, 1), (0xdead, 16)];
    let modifier_fields = message(&[
        (1, Value::Varint(3)),
        (2, Value::Fixed32(7)),
        (9, Value::Len(b"m")),
    ]);
    let modifier_changed = message(&[
        (1, Value::Varint(4)),
        (2, Value::Fixed32(7)),
        (9, Value::Len(b"m")),
    ]);
    let modifier_broken = vec![0x08, 0x80, 0x00];
    let bytes_value = |data: &[u8], compressed: u64| {
        let mut f = vec![(1, 1), (0, 1), (1, 1), (compressed, 1)];
        f.push((data.len() as u64 & 15 | 1 << 4, 6));
        f.push((data.len() as u64 >> 4, 4));
        f.extend(data.iter().map(|&b| (u64::from(b), 8)));
        f
    };
    let small_bytes_value = |data: &[u8], compressed: u64| {
        let mut f = vec![(1, 1), (0, 1), (1, 1), (compressed, 1)];
        f.push((data.len() as u64, 6));
        f.extend(data.iter().map(|&b| (u64::from(b), 8)));
        f
    };
    let ubitvar_size_with_a_longer_selector = vec![
        (1, 1),
        (0, 1),
        (1, 1),
        (0, 1),
        (3 | 1 << 4, 6),
        (0, 4),
        (0xaa, 8),
        (0xbb, 8),
        (0xcc, 8),
    ];
    let noise = rng.bytes(9);
    vec![
        (
            "plain key",
            update_table(0, 1, &bit_string(&next_index_plain_key_no_value(b"key"))),
        ),
        (
            "padding bits set after the last entry",
            update_table(0, 1, &bit_string(&padded)),
        ),
        (
            "jump varint one byte too long",
            update_table(0, 1, &bit_string(&jump_in_two_bytes_for_one)),
        ),
        ("fixed value", update_table(1, 1, &bit_string(&fixed_value))),
        (
            "fixed value in a table without fixed values",
            update_table(0, 1, &bit_string(&fixed_value)),
        ),
        (
            "modifier entry",
            update_table(2, 1, &bit_string(&small_bytes_value(&modifier_fields, 0))),
        ),
        (
            "modifier entry changed in one field",
            update_table(2, 1, &bit_string(&small_bytes_value(&modifier_changed, 0))),
        ),
        (
            "modifier entry the same again",
            update_table(2, 1, &bit_string(&small_bytes_value(&modifier_changed, 0))),
        ),
        (
            "modifier entry with a long varint",
            update_table(2, 1, &bit_string(&small_bytes_value(&modifier_broken, 0))),
        ),
        (
            "compressed modifier entry",
            update_table(2, 1, &bit_string(&small_bytes_value(&modifier_fields, 1))),
        ),
        (
            "ubitvar size",
            update_table(2, 1, &bit_string(&bytes_value(&[7; 20], 0))),
        ),
        (
            "ubitvar size with a longer selector",
            update_table(2, 1, &bit_string(&ubitvar_size_with_a_longer_selector)),
        ),
        (
            "more entries than the data holds",
            update_table(0, 5, &bit_string(&next_index_plain_key_no_value(b"k"))),
        ),
        (
            "unknown table",
            update_table(9, 1, &bit_string(&next_index_plain_key_no_value(b"k"))),
        ),
        (
            "table id past 64 bits of usize",
            update_table(u64::MAX, 0, &[]),
        ),
        ("no entries and no data", message(&[(1, Value::Varint(0))])),
        (
            "count but no data",
            message(&[(1, Value::Varint(0)), (2, Value::Varint(0))]),
        ),
        (
            "fields out of order",
            message(&[
                (2, Value::Varint(1)),
                (1, Value::Varint(0)),
                (
                    3,
                    Value::Len(&bit_string(&next_index_plain_key_no_value(b"z"))),
                ),
            ]),
        ),
        (
            "table id twice",
            message(&[(1, Value::Varint(0)), (1, Value::Varint(0))]),
        ),
        (
            "unknown field",
            message(&[(1, Value::Varint(0)), (4, Value::Varint(0))]),
        ),
        ("noise", update_table(0, 3, &noise)),
    ]
}

#[test]
fn every_string_table_update_whether_modelled_or_not_restores_exactly() {
    let mut rng = Xorshift(0x5717_7ab1_e000_0001);
    let creates = vec![
        (CREATE_STRING_TABLE, create_table(b"plain", None, 0, false)),
        (
            CREATE_STRING_TABLE,
            create_table(b"fixed", Some(16), 0, false),
        ),
        (
            CREATE_STRING_TABLE,
            create_table(b"ActiveModifiers", None, 1, true),
        ),
    ];
    let mut frames = vec![(SIGNON_PACKET, 0, packet_body(creates.clone(), 0, &[]))];
    for round in 0..3u32 {
        for (i, (_, update)) in string_table_updates(&mut rng).into_iter().enumerate() {
            frames.push((
                PACKET | ((i as u32 % 2) * SNAPPY_BIT),
                round * 100 + i as u32,
                packet_body(vec![(UPDATE_STRING_TABLE, update)], 0, &[]),
            ));
        }
        frames.push((
            PACKET,
            round * 100 + 99,
            packet_body(vec![(CLEAR_ALL_STRING_TABLES, vec![])], 0, &[]),
        ));
        frames.push((
            SIGNON_PACKET,
            round * 100 + 99,
            packet_body(creates.clone(), 0, &[]),
        ));
    }
    let kinds = every_codec_gives_back_every_frame(&frames);
    assert!(
        holds(&kinds, &[Kind::StringTable, Kind::Fixed32]),
        "{kinds:?}"
    );
}

fn command(fields: &[(u32, Value<'_>)]) -> Vec<u8> {
    message(&[(1, Value::Len(&message(fields)))])
}

fn user_command_payloads() -> Vec<(&'static str, Vec<u8>)> {
    let floats = |values: &[u32]| {
        let base: Vec<u8> = values
            .iter()
            .flat_map(|&v| {
                let mut f = Vec::new();
                field(&mut f, 4, Value::Fixed32(v));
                f
            })
            .collect();
        message(&[(1, Value::Len(&base))])
    };
    let base_with = |fields: &[(u32, Value<'_>)]| message(&[(1, Value::Len(&message(fields)))]);
    vec![
        (
            "one command",
            command(&[
                (2, Value::Varint(10)),
                (3, Value::Varint(1)),
                (4, Value::Varint(500)),
            ]),
        ),
        (
            "command number wrapping",
            command(&[(2, Value::Varint(u64::MAX)), (3, Value::Varint(1))]),
        ),
        (
            "command number after the wrap",
            command(&[(2, Value::Varint(0)), (3, Value::Varint(1))]),
        ),
        ("no slot", command(&[(2, Value::Varint(3))])),
        (
            "slot u64 max",
            command(&[(3, Value::Varint(u64::MAX)), (2, Value::Varint(3))]),
        ),
        (
            "server tick far from the frame tick",
            command(&[(4, Value::Varint(u64::MAX)), (5, Value::Varint(0))]),
        ),
        (
            "field repeated",
            command(&[(2, Value::Varint(1)), (2, Value::Varint(1))]),
        ),
        (
            "data and delta data",
            command(&[(1, Value::Len(&[])), (6, Value::Len(&[]))]),
        ),
        (
            "delta data",
            command(&[
                (
                    6,
                    Value::Len(&base_with(&[(2, Value::Varint(7)), (10, Value::Varint(1))])),
                ),
                (7, Value::Varint(1)),
            ]),
        ),
        ("unknown outer field", command(&[(9, Value::Varint(1))])),
        (
            "floats on and off the grid",
            command(&[
                (2, Value::Varint(11)),
                (
                    1,
                    Value::Len(&floats(&[
                        0x0000_0000,
                        0x8000_0000,
                        0x7fc0_0000,
                        0x7fc0_0001,
                        0xffc0_0000,
                        0x7f80_0000,
                        0x0000_0001,
                        0x3d00_0000,
                        0x4b80_0000,
                        0x4b7f_ffff,
                        0xcb7f_ffff,
                        0x3f80_0001,
                    ])),
                ),
            ]),
        ),
        (
            "random seed and client tick against their predictions",
            command(&[
                (2, Value::Varint(12)),
                (3, Value::Varint(1)),
                (
                    1,
                    Value::Len(&base_with(&[
                        (2, Value::Varint(u64::MAX)),
                        (10, Value::Varint(0x7fff_ffff)),
                        (17, Value::Varint(0)),
                        (20, Value::Varint(u64::MAX)),
                    ])),
                ),
                (5, Value::Varint(0)),
            ]),
        ),
        (
            "bare tag clearing a prediction",
            command(&[
                (2, Value::Varint(13)),
                (3, Value::Varint(1)),
                (1, Value::Len(&[0x0a, 0x01, 0x17])),
            ]),
        ),
        (
            "inner long varint",
            command(&[(1, Value::Len(&[0x08, 0x80, 0x00]))]),
        ),
        ("two commands", {
            let mut two = command(&[(2, Value::Varint(14))]);
            two.extend(command(&[(2, Value::Varint(15))]));
            two
        }),
        ("not a command", message(&[(2, Value::Len(b"x"))])),
    ]
}

#[test]
fn every_user_command_whether_modelled_or_not_restores_exactly() {
    let mut payloads = user_command_payloads();
    payloads.extend(user_command_payloads());
    let kinds = every_codec_gives_back_every_frame(&in_packets(USER_COMMANDS, &payloads));
    assert!(
        holds(&kinds, &[Kind::UserCmd, Kind::Fixed32, Kind::Varint]),
        "{kinds:?}"
    );
}

#[test]
fn every_packed_sound_parameter_list_whether_well_formed_or_cut_off_restores_exactly() {
    let mut rng = Xorshift(0x50_0d00_0000_0001);
    let mut payloads = Vec::new();
    for _ in 0..40 {
        let mut params = Vec::new();
        for _ in 0..rng.below(5) {
            let size = rng.below(12) as u8;
            params.extend((rng.next() as u32 % 3).to_le_bytes());
            params.extend([rng.next() as u8, size, rng.next() as u8]);
            params.extend(rng.bytes(usize::from(size)));
        }
        params.truncate(rng.below(params.len() as u64 + 2) as usize);
        let event = message(&[
            (1, Value::Varint(1)),
            (5, Value::Len(&params)),
            (5, Value::Len(&params)),
        ]);
        let wrapped = message(&[(1, Value::Len(&event))]);
        payloads.push(("sound event", event));
        payloads.push(("participant sound event", wrapped));
    }
    let frames: Vec<(u32, u32, Vec<u8>)> = payloads
        .iter()
        .enumerate()
        .map(|(i, (what, payload))| {
            let kind = if *what == "sound event" {
                SOUND_EVENT
            } else {
                PARTICIPANT_SOUND_EVENT
            };
            (
                PACKET,
                i as u32,
                packet_body(vec![(kind, payload.clone())], 0, &[]),
            )
        })
        .collect();
    let kinds = every_codec_gives_back_every_frame(&frames);
    assert!(holds(&kinds, &[Kind::Param]), "{kinds:?}");
}

#[test]
fn packet_entities_without_a_schema_or_with_repeated_entity_fields_restore_exactly() {
    let mut rng = Xorshift(0xe171_7100_0000_0001);
    let data = rng.bytes(40);
    let payloads = vec![
        (
            "one entity field",
            message(&[
                (2, Value::Varint(1)),
                (3, Value::Varint(0)),
                (7, Value::Len(&data)),
            ]),
        ),
        (
            "entity field twice",
            message(&[(7, Value::Len(&data)), (7, Value::Len(&data[..3]))]),
        ),
        (
            "serialized entities twice",
            message(&[
                (7, Value::Len(&data)),
                (13, Value::Len(b"a")),
                (13, Value::Len(b"b")),
            ]),
        ),
        (
            "serialized entities before entity data",
            message(&[(13, Value::Len(b"s")), (7, Value::Len(&data))]),
        ),
        (
            "serialized entities alone",
            message(&[(13, Value::Len(b"s"))]),
        ),
        (
            "entity field as a varint",
            message(&[(7, Value::Varint(3))]),
        ),
        (
            "entity field empty",
            message(&[(7, Value::Len(&[])), (16, Value::Varint(u64::MAX))]),
        ),
        (
            "unknown fields around entity data",
            message(&[
                (1000, Value::Len(b"u")),
                (7, Value::Len(&data)),
                (1001, Value::Len(b"v")),
            ]),
        ),
    ];
    let mut frames = vec![
        (SEND_TABLES, 0, rng.bytes(30)),
        (CLASS_INFO, 0, message(&[(1, Value::Len(&rng.bytes(5)))])),
    ];
    frames.extend(in_packets(PACKET_ENTITIES, &payloads));
    let kinds = every_codec_gives_back_every_frame(&frames);
    assert!(
        holds(&kinds, &[Kind::Len, Kind::Bytes, Kind::Form]),
        "{kinds:?}"
    );
}

#[test]
fn random_frames_of_every_kind_restore_exactly_with_verify_off() {
    let mut rng = Xorshift(0xa11f_4a3e_5000_0001);
    for _ in 0..30 {
        let mut frames = Vec::new();
        for _ in 0..rng.below(25) {
            let kinds = [
                NET_TICK,
                PACKET_ENTITIES,
                USER_COMMANDS,
                SOUND_EVENT,
                UPDATE_STRING_TABLE,
                CREATE_STRING_TABLE,
                9999,
            ];
            let messages: Vec<(u32, Vec<u8>)> = (0..rng.below(4))
                .map(|_| {
                    let kind = kinds[rng.below(kinds.len() as u64) as usize];
                    let payload = match rng.below(3) {
                        0 => rng.bytes_below(20),
                        _ => {
                            let picked = non_canonical_protobuf();
                            picked[rng.below(picked.len() as u64) as usize].1.clone()
                        }
                    };
                    (kind, payload)
                })
                .collect();
            let tail_bits = rng.below(9) as usize;
            let tail = rng.bytes(tail_bits.div_ceil(8));
            let tail: Vec<u8> = tail
                .iter()
                .enumerate()
                .map(|(i, &b)| match (i + 1) * 8 > tail_bits {
                    true => b & ((1u16 << (tail_bits - i * 8)) - 1) as u8,
                    false => b,
                })
                .collect();
            let command = [PACKET, SIGNON_PACKET, 13, 1, 2][rng.below(5) as usize]
                | ((rng.below(2) as u32) * SNAPPY_BIT);
            frames.push((
                command,
                rng.next() as u32,
                packet_body(messages, tail_bits, &tail),
            ));
        }
        every_codec_gives_back_every_frame(&frames);
    }
}

#[test]
fn an_archive_of_adversarial_frames_is_the_same_on_one_thread_and_on_four() {
    let mut frames = in_packets(NET_TICK, &non_canonical_protobuf());
    frames.extend(in_packets(USER_COMMANDS, &user_command_payloads()));
    let file = replay(&frames);
    let on = |threads: usize| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap()
            .install(|| {
                Profile::ALL.map(|profile| {
                    let options = PackOptions {
                        profile,
                        verify: false,
                        ..PackOptions::default()
                    };
                    pack(&file, &options).unwrap().archive
                })
            })
    };
    assert_eq!(on(1), on(4));
}

const COUNTED_LENGTHS: ColumnKey = ColumnKey::new(Layer::Message, 1);
const COUNTED_BODIES: ColumnKey = ColumnKey::new(Layer::Message, 2);

#[derive(Default)]
struct MasksEachBodyWithHowManyFramesItSawAndRefusesBang {
    frames_seen: u8,
}

impl FrameCodec for MasksEachBodyWithHowManyFramesItSawAndRefusesBang {
    fn split(
        &mut self,
        _command: u32,
        _tick: u32,
        body: &[u8],
        out: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError> {
        self.frames_seen = self.frames_seen.wrapping_add(1);
        out.push_int(COUNTED_LENGTHS, body.len() as u64)?;
        if body.starts_with(b"!") {
            return Err(SplitError::unsupported(Layer::Message, "bang"));
        }
        let masked: Vec<u8> = body.iter().map(|b| b ^ self.frames_seen).collect();
        out.push_bytes(COUNTED_BODIES, &masked)
    }

    fn join(
        &mut self,
        _command: u32,
        _tick: u32,
        cols: &mut ColumnReader<'_>,
    ) -> Result<Vec<u8>, JoinError> {
        self.frames_seen = self.frames_seen.wrapping_add(1);
        let n = cols.count(COUNTED_LENGTHS)?;
        let masked = cols.bytes(COUNTED_BODIES, n)?;
        Ok(masked.iter().map(|b| b ^ self.frames_seen).collect())
    }
}

fn counting_codecs(level: Level) -> Option<Box<dyn FrameCodec>> {
    match level {
        Level::Raw => Some(Box::new(RawCodec)),
        _ => Some(Box::new(
            MasksEachBodyWithHowManyFramesItSawAndRefusesBang::default(),
        )),
    }
}

#[test]
fn a_frame_refused_by_a_codec_whose_state_it_changed_does_not_yield_an_archive_that_restores_differently()
 {
    let frames: Vec<(u32, u32, Vec<u8>)> = [&b"first"[..], b"!refused", b"after"]
        .iter()
        .enumerate()
        .map(|(tick, body)| (7, tick as u32, body.to_vec()))
        .collect();
    let file = replay(&frames);
    let options = PackOptions {
        level: Level::HIGHEST,
        verify: false,
        codecs: &counting_codecs,
        ..PackOptions::default()
    };
    let Packed { archive, .. } = pack(&file, &options).unwrap();
    let restored = remcoder::archive::unpack_with(&archive, &counting_codecs);
    assert!(
        restored.as_deref().ok() == Some(file.as_slice()),
        "{:?}",
        restored.err()
    );
}

enum FrameOp {
    Int(ColumnKey, u64),
    Bytes(ColumnKey, Vec<u8>),
    Ints(ColumnKey, Vec<u64>, IntLayout),
    Append(Columns),
}

fn int_bytes_in(layout: IntLayout, values: &[u64]) -> IntBytes {
    match layout {
        IntLayout::Varint => values.iter().copied().collect(),
        IntLayout::Fixed(width) => {
            let bytes = values
                .iter()
                .flat_map(|v| v.to_le_bytes().into_iter().take(width))
                .collect();
            IntBytes::from_bytes(layout, bytes).unwrap()
        }
    }
}

fn random_frame(rng: &mut Xorshift, keys: &[ColumnKey]) -> Vec<FrameOp> {
    let pick = |rng: &mut Xorshift| keys[rng.below(keys.len() as u64) as usize];
    let as_bytes = |rng: &mut Xorshift, key: ColumnKey| {
        let clash = rng.below(40) == 0;
        (key.id % 2 == 1) != clash
    };
    (0..rng.below(12))
        .map(|_| {
            let key = pick(rng);
            match (rng.below(4), as_bytes(rng, key)) {
                (3, _) => {
                    let mut more = Columns::default();
                    for _ in 0..rng.below(3) + 1 {
                        let key = pick(rng);
                        let _ = match as_bytes(rng, key) {
                            true => {
                                let bytes = rng.bytes_below(9);
                                more.push_bytes(key, &bytes)
                            }
                            false => more.push_int(key, rng.value()),
                        };
                    }
                    FrameOp::Append(more)
                }
                (_, true) => FrameOp::Bytes(key, rng.bytes_below(9)),
                (2, false) => {
                    let width = [1, 2, 4, 8][rng.below(4) as usize];
                    let layout = match rng.below(2) {
                        0 => IntLayout::Varint,
                        _ => IntLayout::Fixed(width),
                    };
                    let cap = match layout {
                        IntLayout::Fixed(w) if w < 8 => (1u64 << (8 * w)) - 1,
                        _ => u64::MAX,
                    };
                    let values = (0..rng.below(5) + 1)
                        .map(|_| rng.value().min(cap))
                        .collect();
                    FrameOp::Ints(key, values, layout)
                }
                (_, false) => FrameOp::Int(key, rng.value()),
            }
        })
        .collect()
}

fn write_frame(out: &mut dyn ColumnWriter, ops: &[FrameOp]) -> Result<(), SplitError> {
    ops.iter().try_for_each(|op| match op {
        FrameOp::Int(key, v) => out.push_int(*key, *v),
        FrameOp::Bytes(key, b) => out.push_bytes(*key, b),
        FrameOp::Ints(key, values, layout) => out.push_ints(*key, int_bytes_in(*layout, values)),
        FrameOp::Append(more) => out.append_columns(Columns(more.0.clone())),
    })
}

#[test]
fn a_store_holds_exactly_the_frames_it_kept_whatever_the_refused_frames_wrote_before_refusing() {
    let mut rng = Xorshift(0x5eed_0000_0000_c0de);
    let mut runs_that_met_a_clash_at_commit = 0;
    for _ in 0..400 {
        let keys: Vec<ColumnKey> = (0..rng.below(6) + 1)
            .map(|_| ColumnKey::new(Layer::ALL[rng.below(5) as usize], rng.below(16)))
            .collect();
        let mut store = ColumnStore::default();
        let mut kept = Columns::default();
        for _ in 0..rng.below(40) {
            let ops = random_frame(&mut rng, &keys);
            let mut with_frame = Columns(kept.0.clone());
            let model = write_frame(&mut with_frame, &ops);
            store.checkpoint();
            let written = write_frame(&mut store, &ops);
            let refused = rng.below(3) == 0;
            match (written, refused) {
                (Err(_), _) => {
                    assert!(model.is_err());
                    store.roll_back();
                }
                (Ok(()), true) => store.roll_back(),
                (Ok(()), false) => match model {
                    Ok(()) => {
                        store.commit().unwrap();
                        kept = with_frame;
                    }
                    Err(_) => {
                        assert!(store.commit().is_err());
                        runs_that_met_a_clash_at_commit += 1;
                        break;
                    }
                },
            }
            assert_eq!(Columns::from(&store), kept);
        }
    }
    assert!(runs_that_met_a_clash_at_commit > 0);
}

struct KeepsNothing;

impl Sink for KeepsNothing {
    fn put(&mut self, _site: Site, _value: u64) -> Result<(), WalkError> {
        Ok(())
    }
}

fn low_bits(value: u64, n: u32) -> u64 {
    value.checked_shl(64 - n).map_or(0, |v| v >> (64 - n))
}

fn packed_one_bit_at_a_time(fields: &[(u64, u32)]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut len = 0usize;
    for &(value, n) in fields {
        for i in 0..n {
            if len.is_multiple_of(8) {
                bytes.push(0);
            }
            let bit = (value >> i) & 1;
            *bytes.last_mut().unwrap() |= (bit as u8) << (len % 8);
            len += 1;
        }
    }
    bytes
}

#[test]
fn entity_bits_of_every_width_at_every_offset_up_to_the_last_byte_are_written_and_read_back_as_one_bit_at_a_time()
 {
    const EDGE_WIDTHS: [u32; 15] = [0, 1, 2, 7, 8, 9, 31, 32, 33, 55, 56, 57, 63, 64, 64];
    let site = Site::new(9, 0);
    let mut rng = Xorshift(0x5eed_0000_0000_b175);
    for _ in 0..3000 {
        let mut fields: Vec<(u64, u32)> = (0..rng.below(24))
            .map(|_| {
                let n = match rng.below(2) {
                    0 => EDGE_WIDTHS[rng.below(EDGE_WIDTHS.len() as u64) as usize],
                    _ => rng.below(65) as u32,
                };
                (rng.next(), n)
            })
            .collect();
        let bits: u32 = fields.iter().map(|&(_, n)| n).sum();
        fields.push((0, bits.next_multiple_of(8) - bits));

        let mut writer = BitWriter::default();
        fields.iter().for_each(|&(value, n)| writer.push(value, n));
        assert_eq!(writer.bit_len(), (bits as usize).div_ceil(8) * 8);
        let written = writer.into_bytes().unwrap();
        assert_eq!(written, packed_one_bit_at_a_time(&fields));

        let mut reader = Split::new(&written, KeepsNothing);
        for &(value, n) in &fields {
            assert_eq!(reader.bits(site, n), Ok(low_bits(value, n)));
        }
        assert_eq!(reader.bits(site, 0), Ok(0));
        assert_eq!(reader.bits(site, 1), Err(WalkError::Truncated));
        assert_eq!(reader.position(), written.len() * 8);
    }
    let mut unpadded = BitWriter::default();
    unpadded.push(u64::MAX, 63);
    assert_eq!(unpadded.into_bytes(), Err(WalkError::PartialByte));
    let mut reader = Split::new(&[0xff; 9], KeepsNothing);
    assert_eq!(reader.bits(site, 65), Err(WalkError::Truncated));
    assert_eq!(reader.bits(site, 7), Ok(0x7f));
    assert_eq!(reader.bits(site, 64), Ok(u64::MAX));
    assert_eq!(reader.bits(site, 2), Err(WalkError::Truncated));
}

struct EntityLayerRun {
    refused: u64,
    other_fallbacks: u64,
    entity_values: usize,
}

fn entity_layer_on(file: &[u8]) -> EntityLayerRun {
    let walk = container::walk(file);
    let mut codec = MessageCodec::new(Entities::new());
    let mut columns = ColumnStore::default();
    for frame in &walk.frames {
        codec
            .split(frame.command.kind(), frame.tick, frame.body, &mut columns)
            .unwrap();
    }
    codec.finish(&mut columns).unwrap();
    assert!(
        codec.observe_error().is_none(),
        "{:?}",
        codec.observe_error()
    );
    let mut run = EntityLayerRun {
        refused: 0,
        other_fallbacks: 0,
        entity_values: columns
            .iter()
            .filter(|(key, _)| key.layer == Layer::Entity)
            .map(|(_, stored)| stored.len())
            .sum(),
    };
    for ((_, why), (count, _)) in &codec.report().fallbacks {
        match why {
            remcoder::messages::Fallback::EntityRefused => run.refused += count,
            _ => run.other_fallbacks += count,
        }
    }
    run
}

fn packed_at_entities_without_verify_restores_exactly(file: &[u8]) {
    for profile in Profile::ALL {
        let options = PackOptions {
            level: Level::Entities,
            profile,
            verify: false,
            ..PackOptions::default()
        };
        let Packed { archive, report } = pack(file, &options).unwrap();
        assert_eq!(report.level, Level::Entities, "{:?}", report.stepped_down);
        let restored = unpack(&archive);
        assert!(
            restored.as_deref().ok() == Some(file),
            "{profile:?}: {:?}",
            restored.err()
        );
    }
}

fn every_decoder_replay(seed: u64, values: synthetic::Values) -> Vec<u8> {
    use synthetic::*;
    let mut rng = Rng(seed);
    let mut world = World::new(every_decoder_schema());
    let mut replay = Replay::default();
    replay.schema(&world.schema);
    let thing_paths = paths_of(world.serializer_of(1), 7, 3);
    let other_paths = paths_of(world.serializer_of(6), 7, 3);
    let full = Message {
        updates: vec![
            Update::Create {
                slot: 1,
                class: 1,
                serial: 7,
                paths: thing_paths.clone(),
            },
            Update::Create {
                slot: 5,
                class: 6,
                serial: 0x1_ffff,
                paths: other_paths.clone(),
            },
            Update::Create {
                slot: 16383,
                class: 1,
                serial: 0,
                paths: thing_paths.clone(),
            },
        ],
        is_delta: false,
        pvs_bits: false,
        values,
        trailer: vec![],
        serialized: Serialized::Derived,
    };
    let payload = world.payload(&full, &mut rng);
    replay.entities(payload);
    for tick in 0..6 {
        let pick = |rng: &mut Rng, paths: &[Vec<i32>]| -> Vec<Vec<i32>> {
            paths.iter().filter(|_| rng.chance(3)).cloned().collect()
        };
        let delta = Message {
            updates: vec![
                Update::Delta {
                    slot: 1,
                    paths: pick(&mut rng, &thing_paths),
                },
                Update::Delta {
                    slot: 5,
                    paths: pick(&mut rng, &other_paths),
                },
                Update::Delta {
                    slot: 16383,
                    paths: pick(&mut rng, &thing_paths),
                },
            ],
            is_delta: true,
            pvs_bits: tick % 2 == 1,
            values,
            trailer: vec![],
            serialized: if tick % 3 == 0 {
                Serialized::Absent
            } else {
                Serialized::Derived
            },
        };
        let payload = world.payload(&delta, &mut rng);
        replay.entities(payload);
    }
    replay.bytes()
}

#[test]
fn a_synthetic_replay_with_every_field_decoder_goes_through_the_entity_layer_and_restores_exactly()
{
    for values in [synthetic::Values::Random, synthetic::Values::Extreme] {
        let file = every_decoder_replay(0x5eed_0000_0000_0e17, values);
        assert_eq!(first_message_the_reference_decoder_rejects(&file), None);
        let run = entity_layer_on(&file);
        assert_eq!((run.refused, run.other_fallbacks), (0, 0), "{values:?}");
        assert!(run.entity_values > 1000, "{}", run.entity_values);
        packed_at_entities_without_verify_restores_exactly(&file);
    }
}

fn one_class_schema(fields: Vec<synthetic::FieldDef>) -> synthetic::SchemaDef {
    synthetic::SchemaDef {
        serializers: vec![synthetic::SerializerDef {
            name: "CInventedShifter".into(),
            fields,
        }],
        classes: vec![(3, "CInventedShifter".into())],
    }
}

fn full_update(
    world: &synthetic::World,
    slots: &[u32],
    values: synthetic::Values,
) -> synthetic::Message {
    let class = *world.schema.classes.first().map(|(id, _)| id).unwrap();
    let paths = synthetic::paths_of(world.serializer_of(class), 7, 3);
    synthetic::Message {
        updates: slots
            .iter()
            .map(|&slot| synthetic::Update::Create {
                slot,
                class,
                serial: u64::from(slot) * 11,
                paths: paths.clone(),
            })
            .collect(),
        is_delta: false,
        pvs_bits: false,
        values,
        trailer: vec![],
        serialized: synthetic::Serialized::Derived,
    }
}

fn delta_of_every_field(
    world: &synthetic::World,
    slots: &[u32],
    values: synthetic::Values,
) -> synthetic::Message {
    let mut message = full_update(world, slots, values);
    message.is_delta = true;
    message.updates = message
        .updates
        .into_iter()
        .map(|update| match update {
            synthetic::Update::Create { slot, paths, .. } => {
                synthetic::Update::Delta { slot, paths }
            }
            other => other,
        })
        .collect();
    message
}

fn redefined_replay(
    before: Vec<synthetic::FieldDef>,
    after: Vec<synthetic::FieldDef>,
    seed: u64,
) -> Vec<u8> {
    use synthetic::*;
    let mut rng = Rng(seed);
    let mut world = World::new(one_class_schema(before));
    let mut replay = Replay::default();
    replay.schema(&world.schema);
    let slots = [2, 9];
    let payload = world.payload(&full_update(&world, &slots, Values::Random), &mut rng);
    replay.entities(payload);
    for _ in 0..4 {
        let payload = world.payload(
            &delta_of_every_field(&world, &slots, Values::Random),
            &mut rng,
        );
        replay.entities(payload);
    }
    world.redefine(one_class_schema(after));
    replay.schema(&world.schema);
    let payload = world.payload(&full_update(&world, &slots, Values::Wide), &mut rng);
    replay.entities(payload);
    for _ in 0..4 {
        let payload = world.payload(
            &delta_of_every_field(&world, &slots, Values::Wide),
            &mut rng,
        );
        replay.entities(payload);
    }
    replay.bytes()
}

#[test]
fn second_send_tables_that_widen_a_field_keep_values_too_wide_for_the_old_width_exact_without_verify()
 {
    use synthetic::FieldDef;
    let widenings = [
        (
            FieldDef::new("bool", "m_bSwitch"),
            FieldDef::new("uint64", "m_bSwitch"),
        ),
        (
            FieldDef::new("uint8", "m_nNarrow").encoder("fixed8"),
            FieldDef::new("uint32", "m_nNarrow"),
        ),
        (
            FieldDef::new("float32", "m_flTurned"),
            FieldDef::new("int32", "m_flTurned"),
        ),
        (
            FieldDef::new("float32", "m_flSqueezed")
                .bits(8)
                .range(0.0, 1.0),
            FieldDef::new("uint64", "m_flSqueezed").encoder("fixed64"),
        ),
    ];
    for (before, after) in &widenings {
        let file = redefined_replay(vec![before.clone()], vec![after.clone()], 0x6a_0001);
        assert_eq!(first_message_the_reference_decoder_rejects(&file), None);
        assert!(entity_layer_on(&file).entity_values > 0);
        packed_at_entities_without_verify_restores_exactly(&file);
    }
    let (before, after): (Vec<_>, Vec<_>) = widenings.into_iter().unzip();
    let file = redefined_replay(before, after, 0x6a_0002);
    packed_at_entities_without_verify_restores_exactly(&file);
}

fn every_decoder_world_with_both_classes_live(
    rng: &mut synthetic::Rng,
) -> (synthetic::World, synthetic::Replay) {
    use synthetic::*;
    let mut world = World::new(every_decoder_schema());
    let mut replay = Replay::default();
    replay.schema(&world.schema);
    let message = Message {
        updates: vec![
            Update::Create {
                slot: 4,
                class: 1,
                serial: 1,
                paths: paths_of(world.serializer_of(1), 7, 2),
            },
            Update::Create {
                slot: 8,
                class: 6,
                serial: 2,
                paths: paths_of(world.serializer_of(6), 7, 2),
            },
        ],
        is_delta: false,
        pvs_bits: false,
        values: Values::Random,
        trailer: vec![],
        serialized: Serialized::Derived,
    };
    let payload = world.payload(&message, rng);
    replay.entities(payload);
    (world, replay)
}

fn small_delta(world: &synthetic::World, rng: &mut synthetic::Rng) -> synthetic::Message {
    use synthetic::*;
    let updates = world
        .live
        .iter()
        .map(|(&slot, &class)| Update::Delta {
            slot,
            paths: paths_of(world.serializer_of(class), 7, 2)
                .into_iter()
                .filter(|_| rng.chance(4))
                .collect(),
        })
        .collect();
    Message {
        updates,
        is_delta: true,
        pvs_bits: false,
        values: Values::Random,
        trailer: vec![],
        serialized: Serialized::Absent,
    }
}

#[test]
fn a_packet_entities_message_only_observed_between_two_split_ones_leaves_the_next_split_and_exact()
{
    use synthetic::*;
    let mut rng = Rng(0x61_0001);
    let (mut world, mut replay) = every_decoder_world_with_both_classes_live(&mut rng);
    let delta = small_delta(&world, &mut rng);
    let payload = world.payload(&delta, &mut rng);
    replay.entities(payload);
    let observed = small_delta(&world, &mut rng);
    let (data, _) = world.entity_data(&observed, &mut rng);
    replay.entities(raw_message_55(&[(7, &data), (7, &data)], &observed));
    replay.entities(raw_message_55(&[], &message_of(vec![], true)));
    for _ in 0..3 {
        let delta = small_delta(&world, &mut rng);
        let payload = world.payload(&delta, &mut rng);
        replay.entities(payload);
    }
    let file = replay.bytes();
    assert_eq!(first_message_the_reference_decoder_rejects(&file), None);
    let run = entity_layer_on(&file);
    assert_eq!((run.refused, run.other_fallbacks), (0, 0));
    packed_at_entities_without_verify_restores_exactly(&file);
}

#[test]
fn a_bare_tag_before_entity_data_that_deletes_a_slot_and_poisons_then_a_full_update_recreating_it_restores_exactly()
 {
    use synthetic::*;
    let mut rng = Rng(0x60_0007);
    let mut world = World::new(every_decoder_schema());
    let mut replay = Replay::default();
    replay.schema(&world.schema);
    let thing = paths_of(world.serializer_of(1), 7, 2);
    let create = Message {
        updates: vec![Update::Create {
            slot: 5,
            class: 1,
            serial: 1,
            paths: thing.clone(),
        }],
        is_delta: false,
        pvs_bits: false,
        values: Values::Random,
        trailer: vec![],
        serialized: Serialized::Derived,
    };
    let payload = world.payload(&create, &mut rng);
    replay.entities(payload);
    world.live.insert(9, 1);
    let delete_then_update_unknown = Message {
        updates: vec![
            Update::Delete { slot: 5 },
            Update::Delta {
                slot: 9,
                paths: thing[..3].to_vec(),
            },
        ],
        is_delta: true,
        pvs_bits: false,
        values: Values::Random,
        trailer: vec![],
        serialized: Serialized::Absent,
    };
    let (data, _) = world.entity_data(&delete_then_update_unknown, &mut rng);
    let mut bare_tag_first = vec![1 << 3 | 7];
    bare_tag_first.extend(raw_message_55(&[(7, &data)], &delete_then_update_unknown));
    replay.entities(bare_tag_first);
    world.live.clear();
    let recreate = Message {
        updates: vec![
            Update::Create {
                slot: 5,
                class: 6,
                serial: 2,
                paths: paths_of(world.serializer_of(6), 7, 2),
            },
            Update::Create {
                slot: 9,
                class: 1,
                serial: 3,
                paths: thing.clone(),
            },
        ],
        is_delta: false,
        pvs_bits: false,
        values: Values::Extreme,
        trailer: vec![],
        serialized: Serialized::Derived,
    };
    let payload = world.payload(&recreate, &mut rng);
    replay.entities(payload);
    for _ in 0..3 {
        let delta = small_delta(&world, &mut rng);
        let payload = world.payload(&delta, &mut rng);
        replay.entities(payload);
    }
    let file = replay.bytes();
    let run = entity_layer_on(&file);
    assert_eq!((run.refused, run.other_fallbacks), (1, 0));
    assert!(run.entity_values > 0);
    packed_at_entities_without_verify_restores_exactly(&file);
}

struct RefusesOneFrameAfterSplittingIt {
    inner: Box<dyn FrameCodec>,
    frames_seen: u32,
    refuse_at: u32,
}

impl FrameCodec for RefusesOneFrameAfterSplittingIt {
    fn split(
        &mut self,
        kind: u32,
        tick: u32,
        body: &[u8],
        out: &mut dyn remcoder::columns::ColumnWriter,
    ) -> Result<(), remcoder::columns::SplitError> {
        self.frames_seen += 1;
        self.inner.split(kind, tick, body, out)?;
        match self.frames_seen == self.refuse_at {
            true => Err(remcoder::columns::SplitError::unsupported(
                remcoder::columns::Layer::Entity,
                "refused after its state moved",
            )),
            false => Ok(()),
        }
    }

    fn join(
        &mut self,
        kind: u32,
        tick: u32,
        cols: &mut remcoder::columns::ColumnReader<'_>,
    ) -> Result<Vec<u8>, remcoder::columns::JoinError> {
        self.inner.join(kind, tick, cols)
    }

    fn finish(
        &mut self,
        out: &mut dyn remcoder::columns::ColumnWriter,
    ) -> Result<(), remcoder::columns::SplitError> {
        self.inner.finish(out)
    }
}

fn entities_refusing_frame(refuse_at: u32) -> impl Fn(Level) -> Option<Box<dyn FrameCodec>> {
    move |level| match level {
        Level::Entities => Some(Box::new(RefusesOneFrameAfterSplittingIt {
            inner: remcoder::codec::codec_for(level)?,
            frames_seen: 0,
            refuse_at,
        }) as Box<dyn FrameCodec>),
        _ => remcoder::codec::codec_for(level),
    }
}

#[test]
fn an_entity_level_refusal_mid_file_after_the_state_moved_steps_the_level_down_and_restores_exactly()
 {
    use synthetic::*;
    let mut rng = Rng(0x25_b340);
    let (mut world, mut replay) = every_decoder_world_with_both_classes_live(&mut rng);
    for _ in 0..6 {
        let delta = small_delta(&world, &mut rng);
        let payload = world.payload(&delta, &mut rng);
        replay.entities(payload);
    }
    let file = replay.bytes();
    for refuse_at in [3, 5, 9] {
        let factory = entities_refusing_frame(refuse_at);
        let options = PackOptions {
            level: Level::Entities,
            verify: false,
            codecs: &factory,
            ..PackOptions::default()
        };
        let Packed { archive, report } = pack(&file, &options).unwrap();
        assert_eq!(report.level, Level::Messages, "{refuse_at}");
        assert!(!report.stepped_down.is_empty());
        let restored = remcoder::archive::unpack_with(&archive, &factory);
        assert!(
            restored.as_deref().ok() == Some(file.as_slice()),
            "{:?}",
            restored.err()
        );
    }
}

fn message_of(updates: Vec<synthetic::Update>, is_delta: bool) -> synthetic::Message {
    synthetic::Message {
        updates,
        is_delta,
        pvs_bits: false,
        values: synthetic::Values::Random,
        trailer: vec![],
        serialized: synthetic::Serialized::Absent,
    }
}

#[test]
fn one_slot_created_deleted_and_recreated_as_another_class_again_and_again_restores_exactly() {
    use synthetic::*;
    let mut rng = Rng(0xc1a5);
    let mut world = World::new(every_decoder_schema());
    let mut replay = Replay::default();
    replay.schema(&world.schema);
    for (round, class) in [1, 6, 6, 1, 6, 1, 1].into_iter().enumerate() {
        let paths = paths_of(world.serializer_of(class), 7, 2);
        let serial = round as u64 * 3;
        let create = message_of(
            vec![Update::Create {
                slot: 5,
                class,
                serial,
                paths: paths.clone(),
            }],
            round > 0,
        );
        let payload = world.payload(&create, &mut rng);
        replay.entities(payload);
        let delta = message_of(
            vec![Update::Delta {
                slot: 5,
                paths: paths[..paths.len() / 2].to_vec(),
            }],
            true,
        );
        let payload = world.payload(&delta, &mut rng);
        replay.entities(payload);
        let leave_then_delete = match round % 2 {
            0 => vec![Update::Delete { slot: 5 }],
            _ => vec![Update::Leave { slot: 2 }, Update::Delete { slot: 5 }],
        };
        let payload = world.payload(&message_of(leave_then_delete, true), &mut rng);
        replay.entities(payload);
    }
    let file = replay.bytes();
    assert_eq!(first_message_the_reference_decoder_rejects(&file), None);
    let run = entity_layer_on(&file);
    assert_eq!((run.refused, run.other_fallbacks), (0, 0));
    packed_at_entities_without_verify_restores_exactly(&file);
}

fn many_vectors_schema(vectors: usize) -> synthetic::SchemaDef {
    synthetic::SchemaDef {
        serializers: vec![synthetic::SerializerDef {
            name: "CInventedCrowd".into(),
            fields: (0..vectors)
                .map(|i| {
                    synthetic::FieldDef::new(
                        "CNetworkUtlVectorBase< int32 >",
                        &format!("m_vecRow{i}"),
                    )
                })
                .collect(),
        }],
        classes: vec![(0, "CInventedCrowd".into())],
    }
}

fn one_create_with_paths(
    schema: synthetic::SchemaDef,
    paths: Vec<Vec<i32>>,
    values: synthetic::Values,
) -> Vec<u8> {
    use synthetic::*;
    let mut rng = Rng(paths.len() as u64 + 1);
    let mut world = World::new(schema);
    let mut replay = Replay::default();
    replay.schema(&world.schema);
    let class = world.schema.classes[0].0;
    let mut create = message_of(
        vec![Update::Create {
            slot: 0,
            class,
            serial: 0,
            paths,
        }],
        false,
    );
    create.values = values;
    let payload = world.payload(&create, &mut rng);
    replay.entities(payload);
    replay.bytes()
}

#[test]
fn field_paths_at_the_depth_limit_and_at_and_past_the_count_limit_restore_exactly() {
    use synthetic::*;
    let world = World::new(every_decoder_schema());
    let deepest = paths_of(world.serializer_of(1), 7, 2)
        .into_iter()
        .filter(|p| p.len() == 7)
        .collect::<Vec<_>>();
    assert!(!deepest.is_empty());
    let file = one_create_with_paths(every_decoder_schema(), deepest, Values::Extreme);
    assert_eq!(entity_layer_on(&file).refused, 0);
    packed_at_entities_without_verify_restores_exactly(&file);
    let limit = DecodeLimits::default().max_field_paths();
    for (count, refused) in [(limit, 0), (limit + 1, 1)] {
        let paths: Vec<Vec<i32>> = (0..count)
            .map(|n| vec![(n / 4096) as i32, (n % 4096) as i32])
            .collect();
        let file = one_create_with_paths(
            many_vectors_schema(count.div_ceil(4096)),
            paths,
            Values::Random,
        );
        assert_eq!(entity_layer_on(&file).refused, refused, "{count}");
        packed_at_entities_without_verify_restores_exactly(&file);
    }
}

#[test]
fn strings_at_and_past_the_length_limit_and_an_unterminated_string_restore_exactly() {
    use synthetic::*;
    let schema = || one_class_schema(vec![FieldDef::new("CUtlString", "m_szWords")]);
    let limit = DecodeLimits::default().max_field_string_bytes() as u64;
    for (len, refused) in [(limit - 1, 0), (limit, 0), (limit + 1, 1)] {
        let file = one_create_with_paths(schema(), vec![vec![0]], Values::Text(len));
        let run = entity_layer_on(&file);
        packed_at_entities_without_verify_restores_exactly(&file);
        assert_eq!(run.refused, refused, "{len}");
    }
    let mut rng = Rng(0x0e2d);
    let mut world = World::new(schema());
    let mut replay = Replay::default();
    replay.schema(&world.schema);
    let mut create = message_of(
        vec![Update::Create {
            slot: 0,
            class: 3,
            serial: 0,
            paths: vec![vec![0]],
        }],
        false,
    );
    create.values = Values::Text(20);
    let (mut data, _) = world.entity_data(&create, &mut rng);
    data.truncate(data.len() - 2);
    replay.entities(raw_message_55(&[(7, &data)], &create));
    let file = replay.bytes();
    assert_eq!(entity_layer_on(&file).refused, 1);
    packed_at_entities_without_verify_restores_exactly(&file);
}

#[test]
fn every_field_decoder_at_extreme_values_with_trailing_bits_and_hidden_updates_restores_exactly() {
    use synthetic::*;
    for seed in 1..=8u64 {
        let mut rng = Rng(seed * 0x9e37_79b9);
        let mut world = World::new(every_decoder_schema());
        let mut replay = Replay::default();
        replay.schema(&world.schema);
        let thing = paths_of(world.serializer_of(1), 7, 3);
        let other = paths_of(world.serializer_of(6), 7, 3);
        let mut full = message_of(
            vec![
                Update::Create {
                    slot: 0,
                    class: 1,
                    serial: 0,
                    paths: thing.clone(),
                },
                Update::Create {
                    slot: 1,
                    class: 6,
                    serial: 0x1_ffff,
                    paths: other.clone(),
                },
                Update::Create {
                    slot: 16383,
                    class: 6,
                    serial: 1,
                    paths: other.clone(),
                },
            ],
            false,
        );
        full.values = Values::Extreme;
        full.serialized = Serialized::Arbitrary;
        full.trailer = vec![(rng.next(), (seed * 7 % 64) as u32), (rng.next(), 64)];
        let payload = world.payload(&full, &mut rng);
        replay.entities(payload);
        for round in 0..4 {
            let mut delta = message_of(
                vec![
                    Update::Delta {
                        slot: 0,
                        paths: thing.clone(),
                    },
                    Update::Hidden { slot: 1 },
                    Update::Delta {
                        slot: 16383,
                        paths: other.clone(),
                    },
                ],
                true,
            );
            delta.pvs_bits = true;
            delta.values = Values::Extreme;
            delta.trailer = vec![(rng.next(), (round * 13 + seed as u32) % 40)];
            delta.serialized = Serialized::Derived;
            let payload = world.payload(&delta, &mut rng);
            replay.entities(payload);
        }
        let file = replay.bytes();
        assert_eq!(first_message_the_reference_decoder_rejects(&file), None);
        let run = entity_layer_on(&file);
        assert_eq!((run.refused, run.other_fallbacks), (0, 0), "{seed}");
        packed_at_entities_without_verify_restores_exactly(&file);
    }
}

#[test]
fn a_delta_against_an_entity_that_does_not_exist_is_refused_and_restores_exactly() {
    use synthetic::*;
    let mut rng = Rng(0xde17a);
    let (mut world, mut replay) = every_decoder_world_with_both_classes_live(&mut rng);
    world.live.insert(77, 6);
    let ghost = message_of(
        vec![Update::Delta {
            slot: 77,
            paths: paths_of(world.serializer_of(6), 7, 2),
        }],
        true,
    );
    let payload = world.payload(&ghost, &mut rng);
    replay.entities(payload);
    world.live.remove(&77);
    for _ in 0..2 {
        let delta = small_delta(&world, &mut rng);
        let payload = world.payload(&delta, &mut rng);
        replay.entities(payload);
    }
    let file = replay.bytes();
    let run = entity_layer_on(&file);
    assert!(run.refused >= 1);
    packed_at_entities_without_verify_restores_exactly(&file);
}

fn some_field(rng: &mut synthetic::Rng, name: String) -> synthetic::FieldDef {
    use synthetic::FieldDef;
    let n = name.as_str();
    match rng.below(14) {
        0 => FieldDef::new("bool", n),
        1 => FieldDef::new("int32", n),
        2 => FieldDef::new("uint64", n),
        3 => FieldDef::new("uint8", n).encoder("fixed8"),
        4 => FieldDef::new("uint64", n).encoder("fixed64"),
        5 => FieldDef::new("float32", n),
        6 => FieldDef::new("float32", n)
            .bits(1 + rng.below(31) as i32)
            .range(-50.0, 50.0)
            .flags(rng.below(8) as i32),
        7 => FieldDef::new("float32", n).encoder("coord"),
        8 => FieldDef::new("CUtlString", n),
        9 => FieldDef::new("Vector", n),
        10 => FieldDef::new("QAngle", n)
            .bits(1 + rng.below(32) as i32)
            .encoder("qangle_pitch_yaw"),
        11 => FieldDef::new("CNetworkUtlVectorBase< int32 >", n),
        12 => FieldDef::new("uint16[3]", n),
        _ => FieldDef::new("CUtlBinaryBlock", n),
    }
}

fn some_schema(rng: &mut synthetic::Rng, names: &[(i32, String, usize)]) -> synthetic::SchemaDef {
    synthetic::SchemaDef {
        serializers: names
            .iter()
            .map(|(_, class, fields)| synthetic::SerializerDef {
                name: class.clone(),
                fields: (0..*fields)
                    .map(|i| some_field(rng, format!("m_{class}{i}")))
                    .collect(),
            })
            .collect(),
        classes: names
            .iter()
            .map(|(id, class, _)| (*id, class.clone()))
            .collect(),
    }
}

fn some_values(rng: &mut synthetic::Rng) -> synthetic::Values {
    *rng.pick(&[
        synthetic::Values::Random,
        synthetic::Values::Random,
        synthetic::Values::Extreme,
        synthetic::Values::Wide,
    ])
}

fn some_paths(world: &synthetic::World, class: i32, rng: &mut synthetic::Rng) -> Vec<Vec<i32>> {
    let elements = 1 + rng.below(3) as i32;
    let keep = 1 + rng.below(3);
    synthetic::paths_of(world.serializer_of(class), 7, elements)
        .into_iter()
        .filter(|_| rng.below(keep) == 0)
        .collect()
}

fn some_message(
    world: &synthetic::World,
    rng: &mut synthetic::Rng,
    full: bool,
) -> synthetic::Message {
    use synthetic::*;
    let classes: Vec<i32> = world.schema.classes.iter().map(|(id, _)| *id).collect();
    let mut slots: Vec<u32> = (0..1 + rng.below(5))
        .map(|_| rng.below(40) as u32)
        .collect();
    if !full {
        slots.extend(world.live.keys().filter(|_| rng.chance(2)));
    }
    slots.sort_unstable();
    slots.dedup();
    let pvs_bits = rng.chance(2);
    let updates = slots
        .into_iter()
        .map(
            |slot| match (full, world.live.contains_key(&slot), rng.below(10)) {
                (false, true, 0) => Update::Delete { slot },
                (false, true, 1) => Update::Leave { slot },
                (false, true, 2) if pvs_bits => Update::Hidden { slot },
                (false, true, _) => {
                    let class = world.live[&slot];
                    Update::Delta {
                        slot,
                        paths: some_paths(world, class, rng),
                    }
                }
                _ => {
                    let class = *rng.pick(&classes);
                    Update::Create {
                        slot,
                        class,
                        serial: rng.below(1 << 17),
                        paths: some_paths(world, class, rng),
                    }
                }
            },
        )
        .collect();
    Message {
        updates,
        is_delta: !full,
        pvs_bits,
        values: some_values(rng),
        trailer: (0..rng.below(3))
            .map(|_| (rng.next(), rng.below(65) as u32))
            .collect(),
        serialized: *rng.pick(&[
            Serialized::Absent,
            Serialized::Derived,
            Serialized::Arbitrary,
        ]),
    }
}

fn some_replay(seed: u64, with_refusals: bool) -> Vec<u8> {
    use synthetic::*;
    let mut rng = Rng(seed);
    let classes: Vec<(i32, String, usize)> = (0..1 + rng.below(3))
        .map(|i| {
            (
                rng.below(20) as i32 * 3 + i as i32,
                format!("CInventedKind{i}"),
                1 + rng.below(6) as usize,
            )
        })
        .collect();
    let mut world = World::new(some_schema(&mut rng, &classes));
    let mut replay = Replay::default();
    replay.schema(&world.schema);
    let first = some_message(&world, &mut rng, true);
    let payload = world.payload(&first, &mut rng);
    replay.entities(payload);
    for _ in 0..2 + rng.below(7) {
        match (rng.below(16), with_refusals) {
            (0, _) => {
                world.redefine(some_schema(&mut rng, &classes));
                replay.schema(&world.schema);
                world.live.clear();
                let full = some_message(&world, &mut rng, true);
                let payload = world.payload(&full, &mut rng);
                replay.entities(payload);
            }
            (1, _) => {
                let observed = some_message(&world, &mut rng, false);
                let (data, _) = world.entity_data(&observed, &mut rng);
                replay.entities(raw_message_55(&[(7, &data), (7, &data)], &observed));
            }
            (2, true) => {
                let ghost_slot = 40 + rng.below(20) as u32;
                let class = world.schema.classes[0].0;
                world.live.insert(ghost_slot, class);
                let ghost = message_of(
                    vec![Update::Delta {
                        slot: ghost_slot,
                        paths: some_paths(&world, class, &mut rng),
                    }],
                    true,
                );
                let payload = world.payload(&ghost, &mut rng);
                replay.entities(payload);
                world.live.remove(&ghost_slot);
            }
            (3, true) => {
                let bare = some_message(&world, &mut rng, false);
                let (data, _) = world.entity_data(&bare, &mut rng);
                let mut payload = vec![1 << 3 | 7];
                payload.extend(raw_message_55(&[(7, &data)], &bare));
                replay.entities(payload);
                world.live.clear();
                let full = some_message(&world, &mut rng, true);
                let payload = world.payload(&full, &mut rng);
                replay.entities(payload);
            }
            _ => {
                let delta = some_message(&world, &mut rng, false);
                let payload = world.payload(&delta, &mut rng);
                replay.entities(payload);
            }
        }
    }
    replay.bytes()
}

fn first_message_the_reference_decoder_rejects(file: &[u8]) -> Option<String> {
    use pbdems2::entity::{
        ClassInfo, EntityContainer, FieldDecodeContext, PacketEntities, SerializerContainer,
        StringTableContainer,
    };
    use remcoder::adapter::{DECODE_PROFILE, decode_class_info, decode_send_tables};
    let mut entities = EntityContainer::new();
    let mut serializers = None;
    let mut classes = None;
    let mut context = FieldDecodeContext::new(1.0 / 64.0);
    let mut paths = Vec::new();
    for (n, frame) in container::walk(file).frames.iter().enumerate() {
        match frame.command.kind() {
            SEND_TABLES => {
                let flattened = decode_send_tables(frame.body).unwrap();
                serializers = Some(SerializerContainer::parse(flattened, DECODE_PROFILE).unwrap());
            }
            CLASS_INFO => {
                classes = Some(
                    ClassInfo::try_from_entries(decode_class_info(frame.body).unwrap()).unwrap(),
                );
            }
            _ => {
                let packet = remcoder::messages::wire::read_message(frame.body).unwrap();
                let Value::Len(data) = packet[0].value else {
                    return Some(format!("frame {n} is not a packet"));
                };
                let parsed = bits::parse(data).unwrap();
                let (fields, data, _) =
                    remcoder::entity::parse_packet_entities(&parsed.messages[0].payload);
                let message =
                    PacketEntities::new(fields.updated_entries, data, fields.has_pvs_vis_bits);
                let decoded = entities.handle_packet_entities(
                    message,
                    classes.as_ref().unwrap(),
                    serializers.as_ref().unwrap(),
                    &StringTableContainer::default(),
                    &mut context,
                    &mut paths,
                );
                if let Err(e) = decoded {
                    return Some(format!("frame {n}: {e}"));
                }
            }
        }
    }
    None
}

#[test]
fn three_hundred_small_random_mixes_of_entity_edge_cases_restore_exactly_without_verify() {
    let started = std::time::Instant::now();
    let mut refused_with_one_schema = 0;
    let mut refused_on_purpose = 0;
    for seed in 1..=300u64 {
        let with_refusals = seed > 150;
        let file = some_replay(seed.wrapping_mul(0x2545_f491_4f6c_dd1d), with_refusals);
        let run = entity_layer_on(&file);
        let schemas = container::walk(&file)
            .frames
            .iter()
            .filter(|frame| frame.command.kind() == SEND_TABLES)
            .count();
        match (with_refusals, schemas) {
            (true, _) => refused_on_purpose += run.refused,
            (false, 1) => refused_with_one_schema += run.refused,
            (false, _) => {}
        }
        if !with_refusals {
            assert_eq!(
                first_message_the_reference_decoder_rejects(&file),
                None,
                "seed {seed}"
            );
        }
        assert_eq!(run.other_fallbacks, 0, "seed {seed}");
        let options = PackOptions {
            level: Level::Entities,
            profile: Profile::ALL[seed as usize % 3],
            verify: false,
            ..PackOptions::default()
        };
        let Packed { archive, report } = pack(&file, &options).unwrap();
        assert_eq!(report.level, Level::Entities, "seed {seed}");
        let restored = unpack(&archive);
        assert!(
            restored.as_deref().ok() == Some(file.as_slice()),
            "seed {seed}: {:?}",
            restored.err()
        );
    }
    assert_eq!(refused_with_one_schema, 0);
    assert!(refused_on_purpose > 0);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
}
