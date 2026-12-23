use md5::{Digest, Md5};

use super::*;

pub(super) const USER_COMMANDS: u32 = 76;
pub(super) const MODELLED_FORM: u64 = 2;

const COMMAND_FIELD: u32 = 1;

const DATA: u32 = 1;
const CMD_NUMBER: u32 = 2;
const PLAYER_SLOT: u32 = 3;
const SERVER_TICK: u32 = 4;
const CLIENT_TICK: u32 = 5;
const DELTA_DATA: u32 = 6;
const DELTA_PROCESSED: u32 = 7;

#[derive(Clone, Copy)]
enum Outer {
    Count = 0x4000_0000,
    Tags,
    Slot,
    CmdNumber,
    ServerTick,
    ClientTick,
    Processed,
}

const TOP: Top = Top::Message(USER_COMMANDS);

fn outer(c: Outer) -> ColumnKey {
    keys::key(Kind::UserCmd, TOP, Path::ROOT.field(c as u32))
}

const BASE_FIELD: u32 = 1;
const BASE_CLIENT_TICK_FIELD: u32 = 2;
const BASE_RANDOM_SEED_FIELD: u32 = 10;
const BASE_FIELDS_PREDICTED_UNCHANGED: [u32; 3] = [1, 17, 20];

const RANDOM_SEED_MASK: u32 = 0x7fff_ffff;

const GRID_STEPS_PER_UNIT: f32 = 32.0;
const LARGEST_EXACT_F32_INTEGER: f32 = 16_777_216.0;
const OFF_GRID: u64 = 0;

fn inner_root() -> Path {
    Path::ROOT.field(0x4100_0000)
}

fn base_path() -> Path {
    inner_root().field(BASE_FIELD)
}

fn base_client_tick_path() -> Path {
    base_path().field(BASE_CLIENT_TICK_FIELD)
}

fn top_level_tags_of(field: u32) -> ColumnKey {
    keys::key(Kind::Tag, TOP, Path::ROOT.field(0x4200_0000).field(field))
}

pub(super) fn zigzag(d: u64) -> u64 {
    let d = d as i64;
    ((d << 1) ^ (d >> 63)) as u64
}

pub(super) fn unzigzag(z: u64) -> u64 {
    (z >> 1) ^ (z & 1).wrapping_neg()
}

fn random_seed_of(cmd_number: u64) -> u64 {
    let digest = Md5::digest((cmd_number as u32).to_le_bytes());
    u64::from(u32::from_le_bytes([digest[6], digest[7], digest[8], digest[9]]) & RANDOM_SEED_MASK)
}

fn exact_grid_steps(v: u32) -> Option<i64> {
    let k = f32::from_bits(v) * GRID_STEPS_PER_UNIT;
    let fits = k.is_finite() && k.trunc() == k && k.abs() < LARGEST_EXACT_F32_INTEGER;
    let k = k as i64;
    (fits && float_of_grid_steps(k) == v).then_some(k)
}

fn float_of_grid_steps(k: i64) -> u32 {
    ((k as f32) / GRID_STEPS_PER_UNIT).to_bits()
}

#[derive(Clone, Copy, Debug, Default)]
struct Leaf {
    last: u64,
    last_grid_value_and_step: Option<(i64, i64)>,
}

#[derive(Debug, Default)]
struct Slot {
    cmd_number: u64,
    leaves: BTreeMap<Path, Leaf>,
}

#[derive(Debug, Default)]
pub(super) struct State {
    slots: BTreeMap<u64, Slot>,
    server_tick_offset: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
    NotPredicted,
    Md5OfCommandNumber,
    PreviousPlusOne,
    SameAsPrevious,
}

fn rule(at: Path) -> Rule {
    let base = base_path();
    let predicted_unchanged = |p: Path| {
        BASE_FIELDS_PREDICTED_UNCHANGED
            .iter()
            .any(|&f| p == base.field(f))
    };
    match at {
        p if p == base.field(BASE_RANDOM_SEED_FIELD) => Rule::Md5OfCommandNumber,
        p if p == base_client_tick_path() => Rule::PreviousPlusOne,
        p if predicted_unchanged(p) => Rule::SameAsPrevious,
        _ => Rule::NotPredicted,
    }
}

impl Slot {
    fn varint_prediction(&self, at: Path, cmd_number: Option<u64>) -> (Rule, u64) {
        let last = self.leaves.get(&at).map_or(0, |l| l.last);
        match rule(at) {
            Rule::NotPredicted => (Rule::NotPredicted, 0),
            Rule::Md5OfCommandNumber => (
                Rule::Md5OfCommandNumber,
                cmd_number.map_or(0, random_seed_of),
            ),
            Rule::PreviousPlusOne => (Rule::PreviousPlusOne, last.wrapping_add(1)),
            Rule::SameAsPrevious => (Rule::SameAsPrevious, last),
        }
    }

    fn encode_varint(&mut self, at: Path, v: u64, cmd_number: Option<u64>) -> u64 {
        let stored = match self.varint_prediction(at, cmd_number) {
            (Rule::NotPredicted, _) => v,
            (Rule::Md5OfCommandNumber, p) => v ^ p,
            (_, p) => zigzag(v.wrapping_sub(p)),
        };
        self.leaves.entry(at).or_default().last = v;
        stored
    }

    fn decode_varint(&mut self, at: Path, stored: u64, cmd_number: Option<u64>) -> u64 {
        let v = match self.varint_prediction(at, cmd_number) {
            (Rule::NotPredicted, _) => stored,
            (Rule::Md5OfCommandNumber, p) => stored ^ p,
            (_, p) => p.wrapping_add(unzigzag(stored)),
        };
        self.leaves.entry(at).or_default().last = v;
        v
    }

    fn encode_float(&mut self, at: Path, v: u32) -> u64 {
        let leaf = self.leaves.entry(at).or_default();
        let stored = match exact_grid_steps(v) {
            Some(k) => zigzag(k.wrapping_sub(predicted_grid_steps(leaf)) as u64) + 1,
            None => OFF_GRID,
        };
        remember_float(leaf, v);
        stored
    }

    fn decode_float(&mut self, at: Path, stored: u64) -> Option<u32> {
        let leaf = self.leaves.entry(at).or_default();
        let k = match stored {
            OFF_GRID => return None,
            s => predicted_grid_steps(leaf).wrapping_add(unzigzag(s - 1) as i64),
        };
        let v = float_of_grid_steps(k);
        remember_float(leaf, v);
        Some(v)
    }
}

fn predicted_grid_steps(leaf: &Leaf) -> i64 {
    leaf.last_grid_value_and_step
        .map_or(0, |(k, dk)| k.wrapping_add(dk))
}

fn remember_float(leaf: &mut Leaf, v: u32) {
    let previous = leaf.last_grid_value_and_step;
    leaf.last_grid_value_and_step = exact_grid_steps(v).map(|k| {
        let step = previous.map_or(0, |(previous_k, _)| k.wrapping_sub(previous_k));
        (k, step)
    });
    leaf.last = u64::from(v);
}

struct Command<'a> {
    tags: Vec<u64>,
    slot: Option<u64>,
    cmd_number: Option<u64>,
    server_tick: Option<u64>,
    client_tick: Option<u64>,
    processed: Option<u64>,
    inner: Option<(u32, Vec<(u32, Node<'a>)>)>,
}

impl<E: EntityCodec> MessageCodec<E> {
    fn parse_command<'a>(&mut self, b: &'a [u8], schema: Option<u16>) -> Option<Command<'a>> {
        let mut c = Command {
            tags: Vec::new(),
            slot: None,
            cmd_number: None,
            server_tick: None,
            client_tick: None,
            processed: None,
            inner: None,
        };
        for Field { number, value } in wire::read_message(b).ok()? {
            let destination = match (number, value) {
                (CMD_NUMBER, Value::Varint(v)) => (&mut c.cmd_number, v),
                (PLAYER_SLOT, Value::Varint(v)) => (&mut c.slot, v),
                (SERVER_TICK, Value::Varint(v)) => (&mut c.server_tick, v),
                (CLIENT_TICK, Value::Varint(v)) => (&mut c.client_tick, v),
                (DELTA_PROCESSED, Value::Varint(v)) => (&mut c.processed, v),
                (DATA | DELTA_DATA, Value::Len(s)) if c.inner.is_none() => {
                    let tree = self
                        .tree(s, schema, Scope::Message(USER_COMMANDS), 0)
                        .ok()?;
                    c.inner = Some((number, tree));
                    c.tags.push(u64::from(number) << 3 | 2);
                    continue;
                }
                _ => return None,
            };
            let (field, v) = destination;
            let seen_twice = field.replace(v).is_some();
            if seen_twice {
                return None;
            }
            c.tags.push(u64::from(number) << 3);
        }
        Some(c)
    }

    pub(super) fn split_user_commands(
        &mut self,
        payload: &[u8],
        out: &mut dyn ColumnWriter,
    ) -> Result<bool, SplitError> {
        let schema = schema_id("CCitadelUserCmdPB");
        let Ok(fields) = wire::read_message(payload) else {
            return Ok(false);
        };
        let mut commands = Vec::with_capacity(fields.len());
        for f in fields {
            let parsed = match (f.number, f.value) {
                (COMMAND_FIELD, Value::Len(b)) => self.parse_command(b, schema),
                _ => None,
            };
            match parsed {
                Some(c) => commands.push(c),
                None => return Ok(false),
            }
        }
        out.push_int(keys::key(Kind::Form, TOP, Path::ROOT), MODELLED_FORM)?;
        out.push_int(outer(Outer::Count), commands.len() as u64)?;
        let tick = u64::from(self.frame_tick);
        commands
            .iter()
            .try_for_each(|c| self.user_commands.emit(c, tick, out))?;
        Ok(true)
    }

    pub(super) fn join_user_commands(
        &mut self,
        cols: &mut ColumnReader<'_>,
    ) -> Result<Vec<u8>, JoinError> {
        let schema = schema_id("CCitadelUserCmdPB");
        let n = cols.int(outer(Outer::Count))?;
        let tick = u64::from(self.frame_tick);
        let mut out = Vec::new();
        for _ in 0..n {
            let command = self.user_commands.join(cols, tick, schema)?;
            wire::put_field(
                &mut out,
                &Field {
                    number: COMMAND_FIELD,
                    value: Value::Len(&command),
                },
            );
        }
        Ok(out)
    }
}

impl State {
    fn emit(
        &mut self,
        c: &Command<'_>,
        tick: u64,
        out: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError> {
        c.tags
            .iter()
            .try_for_each(|t| out.push_int(outer(Outer::Tags), *t))?;
        out.push_int(outer(Outer::Tags), END_OF_MESSAGE_TAG)?;
        if let Some(s) = c.slot {
            out.push_int(outer(Outer::Slot), s)?;
        }
        let slot = self.slots.entry(c.slot.unwrap_or(u64::MAX)).or_default();
        if let Some(n) = c.cmd_number {
            out.push_int(
                outer(Outer::CmdNumber),
                zigzag(n.wrapping_sub(slot.cmd_number.wrapping_add(1))),
            )?;
            slot.cmd_number = n;
        }
        if let Some(t) = c.server_tick {
            let offset = t.wrapping_sub(tick);
            out.push_int(
                outer(Outer::ServerTick),
                zigzag(offset.wrapping_sub(self.server_tick_offset)),
            )?;
            self.server_tick_offset = offset;
        }
        if let Some((field, tree)) = &c.inner {
            emit_inner(
                tree,
                top_level_tags_of(*field),
                inner_root(),
                slot,
                c.cmd_number,
                out,
            )?;
        }
        if let Some(t) = c.client_tick {
            let base_tick = slot
                .leaves
                .get(&base_client_tick_path())
                .map_or(0, |l| l.last);
            out.push_int(outer(Outer::ClientTick), zigzag(t.wrapping_sub(base_tick)))?;
        }
        if let Some(p) = c.processed {
            out.push_int(outer(Outer::Processed), p)?;
        }
        Ok(())
    }

    fn join(
        &mut self,
        cols: &mut ColumnReader<'_>,
        tick: u64,
        schema: Option<u16>,
    ) -> Result<Vec<u8>, JoinError> {
        let mut tags = Vec::new();
        loop {
            match cols.int(outer(Outer::Tags))? {
                END_OF_MESSAGE_TAG => break,
                t => tags.push(t),
            }
        }
        let has = |n: u32| tags.iter().any(|t| t >> 3 == u64::from(n));
        let slot_number = match has(PLAYER_SLOT) {
            true => Some(cols.int(outer(Outer::Slot))?),
            false => None,
        };
        let slot = self
            .slots
            .entry(slot_number.unwrap_or(u64::MAX))
            .or_default();
        let cmd_number = match has(CMD_NUMBER) {
            true => {
                let n = slot
                    .cmd_number
                    .wrapping_add(1)
                    .wrapping_add(unzigzag(cols.int(outer(Outer::CmdNumber))?));
                slot.cmd_number = n;
                Some(n)
            }
            false => None,
        };
        let server_tick = match has(SERVER_TICK) {
            true => {
                let offset = self
                    .server_tick_offset
                    .wrapping_add(unzigzag(cols.int(outer(Outer::ServerTick))?));
                self.server_tick_offset = offset;
                Some(tick.wrapping_add(offset))
            }
            false => None,
        };
        let inner_field = tags
            .iter()
            .map(|t| (t >> 3) as u32)
            .find(|&n| n == DATA || n == DELTA_DATA);
        let inner = match inner_field {
            Some(f) => Some(join_inner(
                cols,
                top_level_tags_of(f),
                inner_root(),
                schema,
                slot,
                cmd_number,
                0,
            )?),
            None => None,
        };
        let client_tick = match has(CLIENT_TICK) {
            true => {
                let base_tick = slot
                    .leaves
                    .get(&base_client_tick_path())
                    .map_or(0, |l| l.last);
                Some(base_tick.wrapping_add(unzigzag(cols.int(outer(Outer::ClientTick))?)))
            }
            false => None,
        };
        let processed = match has(DELTA_PROCESSED) {
            true => Some(cols.int(outer(Outer::Processed))?),
            false => None,
        };
        let mut out = Vec::new();
        for t in &tags {
            let number = (t >> 3) as u32;
            let value = match (number, t & 7) {
                (CMD_NUMBER, 0) => cmd_number.map(Value::Varint),
                (PLAYER_SLOT, 0) => slot_number.map(Value::Varint),
                (SERVER_TICK, 0) => server_tick.map(Value::Varint),
                (CLIENT_TICK, 0) => client_tick.map(Value::Varint),
                (DELTA_PROCESSED, 0) => processed.map(Value::Varint),
                (DATA | DELTA_DATA, 2) => inner.as_deref().map(Value::Len),
                _ => None,
            }
            .ok_or(JoinError::invalid(Layer::Message, "user command tag"))?;
            wire::put_field(&mut out, &Field { number, value });
        }
        Ok(out)
    }
}

fn emit_inner(
    tree: &[(u32, Node<'_>)],
    tags: ColumnKey,
    path: Path,
    slot: &mut Slot,
    cmd_number: Option<u64>,
    out: &mut dyn ColumnWriter,
) -> Result<(), SplitError> {
    for (number, node) in tree {
        let at = path.field(*number);
        let tag = (u64::from(*number) << 3)
            | match node {
                Node::Scalar(v) => u64::from(v.wire_type()),
                Node::BytesNotMessage(_) => 2 | MESSAGE_FIELD_STORED_AS_BYTES,
                _ => 2,
            };
        out.push_int(tags, tag)?;
        match node {
            Node::Scalar(Value::Varint(v)) => out.push_int(
                keys::key(Kind::Varint, TOP, at),
                slot.encode_varint(at, *v, cmd_number),
            )?,
            Node::Scalar(Value::Fixed32(v)) => {
                let grid = slot.encode_float(at, *v);
                out.push_int(keys::key(Kind::UserCmd, TOP, at), grid)?;
                if grid == OFF_GRID {
                    push_fixed32(out, keys::key(Kind::Fixed32, TOP, at), *v)?;
                }
            }
            Node::Scalar(Value::Fixed64(v)) => {
                push_fixed64(out, keys::key(Kind::Fixed64, TOP, at), *v)?
            }
            Node::Scalar(Value::BareTag) => {
                slot.leaves.remove(&at);
            }
            Node::Message(t) => {
                emit_inner(t, keys::key(Kind::Tag, TOP, at), at, slot, cmd_number, out)?
            }
            Node::Scalar(Value::Len(s))
            | Node::Bytes(s)
            | Node::BytesNotMessage(s)
            | Node::PacketData(s)
            | Node::EntityData(s)
            | Node::SoundParams(s) => {
                out.push_int(keys::key(Kind::Len, TOP, at), s.len() as u64)?;
                out.push_bytes(keys::key(Kind::Bytes, TOP, at), s)?;
            }
        }
    }
    out.push_int(tags, END_OF_MESSAGE_TAG)
}

fn join_inner(
    cols: &mut ColumnReader<'_>,
    tags: ColumnKey,
    path: Path,
    schema: Option<u16>,
    slot: &mut Slot,
    cmd_number: Option<u64>,
    depth: usize,
) -> Result<Vec<u8>, JoinError> {
    let mut out = Vec::new();
    loop {
        let tag = cols.int(tags)?;
        if tag == END_OF_MESSAGE_TAG {
            return Ok(out);
        }
        let number = u32::try_from((tag & !MESSAGE_FIELD_STORED_AS_BYTES) >> 3)
            .map_err(|_| JoinError::invalid(Layer::Message, "tag"))?;
        let at = path.field(number);
        let nested;
        let value = match tag & 7 {
            0 => Value::Varint(slot.decode_varint(
                at,
                cols.int(keys::key(Kind::Varint, TOP, at))?,
                cmd_number,
            )),
            1 => Value::Fixed64(read_fixed64(cols, keys::key(Kind::Fixed64, TOP, at))?),
            5 => {
                let grid = cols.int(keys::key(Kind::UserCmd, TOP, at))?;
                let v = match slot.decode_float(at, grid) {
                    Some(v) => v,
                    None => {
                        let v = read_fixed32(cols, keys::key(Kind::Fixed32, TOP, at))?;
                        remember_float(slot.leaves.entry(at).or_default(), v);
                        v
                    }
                };
                Value::Fixed32(v)
            }
            7 => {
                slot.leaves.remove(&at);
                Value::BareTag
            }
            2 => {
                nested = match (
                    tag & MESSAGE_FIELD_STORED_AS_BYTES != 0,
                    child(schema, number),
                ) {
                    (false, Some(c)) if depth < MAX_NESTING_DEPTH => join_inner(
                        cols,
                        keys::key(Kind::Tag, TOP, at),
                        at,
                        Some(c),
                        slot,
                        cmd_number,
                        depth + 1,
                    )?,
                    _ => {
                        let n = usize::try_from(cols.int(keys::key(Kind::Len, TOP, at))?)
                            .map_err(|_| JoinError::invalid(Layer::Message, "length"))?;
                        cols.bytes(keys::key(Kind::Bytes, TOP, at), n)?.to_vec()
                    }
                };
                Value::Len(&nested)
            }
            _ => return Err(JoinError::invalid(Layer::Message, "wire type")),
        };
        wire::put_field(&mut out, &Field { number, value });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_and_zigzag() {
        assert_eq!(exact_grid_steps(1.5f32.to_bits()), Some(48));
        assert_eq!(exact_grid_steps((-0.0f32).to_bits()), None);
        assert_eq!(exact_grid_steps(0.1f32.to_bits()), None);
        assert_eq!(exact_grid_steps(f32::NAN.to_bits()), None);
        for d in [0u64, 1, u64::MAX, 1 << 63, 12345] {
            assert_eq!(unzigzag(zigzag(d)), d);
        }
    }

    #[test]
    fn float_model_round_trips() {
        let values = [0.0f32, 1.0, 1.5, 2.0, 0.1, 2.5, -3.0, -0.0, 1e30, 7.25];
        let mut a = Slot::default();
        let mut b = Slot::default();
        let at = inner_root().field(2).field(1);
        for v in values {
            let stored = a.encode_float(at, v.to_bits());
            let back = b.decode_float(at, stored).unwrap_or_else(|| {
                remember_float(b.leaves.entry(at).or_default(), v.to_bits());
                v.to_bits()
            });
            assert_eq!(back, v.to_bits());
        }
    }
}
