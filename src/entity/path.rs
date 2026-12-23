use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::sync::LazyLock;

use pbdems2::entity::field_path::FieldPath;

use super::WalkError;
use super::bits::{BitIo, Site};

const UPSTREAM_HUFFMAN_WEIGHTS_BY_OP: [usize; 40] = [
    36271, 10334, 1375, 646, 4128, 35, 3, 521, 2942, 560, 471, 10530, 251, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 310, 2, 1, 1837, 149, 300, 634, 1, 1, 1, 76, 271, 99, 25474,
];

pub const FINISH: usize = 39;

const COMPONENT_MASKS: [i64; 7] = [2047, 4095, 2047, 255, 127, 15, 15];

struct Node {
    weight: usize,
    num: usize,
    kind: NodeKind,
}

enum NodeKind {
    Leaf(usize),
    Branch(Box<Node>, Box<Node>),
}

impl Node {
    fn upstream_pop_order_lightest_then_highest_number(&self) -> (Reverse<usize>, usize) {
        (Reverse(self.weight), self.num)
    }
}

impl Ord for Node {
    fn cmp(&self, other: &Self) -> Ordering {
        self.upstream_pop_order_lightest_then_highest_number()
            .cmp(&other.upstream_pop_order_lightest_then_highest_number())
    }
}

impl PartialOrd for Node {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Node {}

static OP_CODES_LSB_FIRST: LazyLock<[(u64, u32); 40]> = LazyLock::new(|| {
    let mut heap: BinaryHeap<Node> = UPSTREAM_HUFFMAN_WEIGHTS_BY_OP
        .iter()
        .enumerate()
        .map(|(num, &weight)| Node {
            weight,
            num,
            kind: NodeKind::Leaf(num),
        })
        .collect();
    let mut num = UPSTREAM_HUFFMAN_WEIGHTS_BY_OP.len();
    while heap.len() > 1 {
        let (Some(left), Some(right)) = (heap.pop(), heap.pop()) else {
            break;
        };
        heap.push(Node {
            weight: left.weight + right.weight,
            num,
            kind: NodeKind::Branch(Box::new(left), Box::new(right)),
        });
        num += 1;
    }
    let mut codes = [(0, 0); 40];
    let mut stack: Vec<(&Node, u64, u32)> =
        heap.peek().map(|root| (root, 0, 0)).into_iter().collect();
    while let Some((node, code, len)) = stack.pop() {
        match &node.kind {
            NodeKind::Leaf(op) => codes[*op] = (code, len),
            NodeKind::Branch(zero, one) => {
                stack.push((zero, code, len + 1));
                stack.push((one, code | 1 << len, len + 1));
            }
        }
    }
    codes
});

pub fn op_code(op: usize) -> Option<(u64, u32)> {
    OP_CODES_LSB_FIRST.get(op).copied()
}

pub const LONGEST_OP_CODE_BITS: u32 = 32;

const QUICK_OP_CODE_BITS: u32 = 8;
const NOT_QUICK: u16 = u16::MAX;

static QUICK_OP_AND_LEN_BY_NEXT_BITS: LazyLock<[u16; 1 << QUICK_OP_CODE_BITS]> =
    LazyLock::new(|| {
        let mut table = [NOT_QUICK; 1 << QUICK_OP_CODE_BITS];
        for (op, &(code, len)) in OP_CODES_LSB_FIRST.iter().enumerate() {
            if len == 0 || len > QUICK_OP_CODE_BITS {
                continue;
            }
            for high in 0..1u64 << (QUICK_OP_CODE_BITS - len) {
                table[(code | high << len) as usize] = (op as u16) | (len as u16) << 8;
            }
        }
        table
    });

pub fn decode_op(next_bits: u64, available: u32) -> Result<(usize, u32), WalkError> {
    let quick = QUICK_OP_AND_LEN_BY_NEXT_BITS[(next_bits & 0xff) as usize];
    if quick != NOT_QUICK {
        let len = u32::from(quick >> 8);
        return match len <= available {
            true => Ok((usize::from(quick & 0xff), len)),
            false => Err(WalkError::Truncated),
        };
    }
    for len in QUICK_OP_CODE_BITS + 1..=LONGEST_OP_CODE_BITS {
        if len > available {
            return Err(WalkError::Truncated);
        }
        let code = next_bits & ((1u64 << len) - 1);
        if let Some(op) = OP_CODES_LSB_FIRST.iter().position(|&c| c == (code, len)) {
            return Ok((op, len));
        }
    }
    Err(WalkError::BadFieldOp)
}

fn set(fp: &mut FieldPath, i: usize, value: i64) -> Result<(), WalkError> {
    match (0..=COMPONENT_MASKS[i]).contains(&value) {
        true => {
            fp.data[i] = value as i16;
            Ok(())
        }
        false => Err(WalkError::BadFieldPath),
    }
}

fn inc_at(fp: &mut FieldPath, i: usize, delta: i64) -> Result<(), WalkError> {
    set(fp, i, i64::from(fp.data[i]) + delta)
}

fn inc_last(fp: &mut FieldPath, delta: i64) -> Result<(), WalkError> {
    inc_at(fp, fp.last, delta)
}

fn push(fp: &mut FieldPath, value: i64) -> Result<(), WalkError> {
    if fp.last >= fp.data.len() - 1 {
        return Err(WalkError::BadFieldPath);
    }
    set(fp, fp.last + 1, value)?;
    fp.last += 1;
    Ok(())
}

fn pop(fp: &mut FieldPath, n: usize) -> Result<(), WalkError> {
    let last = fp.last.checked_sub(n).ok_or(WalkError::BadFieldPath)?;
    fp.data[last + 1..=fp.last].fill(0);
    fp.last = last;
    Ok(())
}

pub fn apply<I: BitIo + ?Sized>(
    op: usize,
    fp: &mut FieldPath,
    io: &mut I,
    site: Site,
) -> Result<(), WalkError> {
    let argument_site = |k: u16| site.with_part(site.part + k);
    let fp_arg = |io: &mut I, k| io.ubitvarfp(argument_site(k)).map(i64::from);
    let bitvar = |io: &mut I, k| io.ubitvar(argument_site(k)).map(i64::from);
    let bits = |io: &mut I, k, n| io.bits(argument_site(k), n).map(|v| v as i64);
    let varint32 = |io: &mut I, k| {
        io.uvarint(argument_site(k), 5).map(|n| {
            let n = n as u32;
            i64::from((n >> 1) as i32 ^ -((n & 1) as i32))
        })
    };
    let non_topographical_increments =
        |fp: &mut FieldPath, io: &mut I, extra: i64| -> Result<(), WalkError> {
            for i in 0..=fp.last {
                if io.bits(argument_site(0), 1)? == 1 {
                    let delta = varint32(io, 1)?;
                    inc_at(fp, i, delta + extra)?;
                }
            }
            Ok(())
        };
    match op {
        0..=3 => inc_last(fp, op as i64 + 1),
        4 => inc_last(fp, fp_arg(io, 0)? + 5),
        5 => push(fp, 0),
        6 => push(fp, fp_arg(io, 0)?),
        7 => {
            inc_last(fp, 1)?;
            push(fp, 0)
        }
        8 => {
            inc_last(fp, 1)?;
            push(fp, fp_arg(io, 0)?)
        }
        9 => {
            inc_last(fp, fp_arg(io, 0)?)?;
            push(fp, 0)
        }
        10 => {
            inc_last(fp, fp_arg(io, 0)? + 2)?;
            push(fp, fp_arg(io, 1)? + 1)
        }
        11 => {
            inc_last(fp, bits(io, 0, 3)? + 2)?;
            push(fp, bits(io, 1, 3)? + 1)
        }
        12 => {
            inc_last(fp, bits(io, 0, 4)? + 2)?;
            push(fp, bits(io, 1, 4)? + 1)
        }
        13..=24 => {
            let (pushed_components, five_bit_components, last_increment) = match op {
                13 => (2, false, 0),
                14 => (2, true, 0),
                15 => (3, false, 0),
                16 => (3, true, 0),
                17 => (2, false, 1),
                18 => (2, true, 1),
                19 => (3, false, 1),
                20 => (3, true, 1),
                21 => (2, false, 2),
                22 => (2, true, 2),
                23 => (3, false, 2),
                _ => (3, true, 2),
            };
            match last_increment {
                0 => {}
                1 => inc_last(fp, 1)?,
                _ => inc_last(fp, bitvar(io, 0)? + 2)?,
            }
            for _ in 0..pushed_components {
                let value = match five_bit_components {
                    true => bits(io, 1, 5)?,
                    false => fp_arg(io, 1)?,
                };
                push(fp, value)?;
            }
            Ok(())
        }
        25 => {
            let n = bitvar(io, 0)?;
            inc_last(fp, bitvar(io, 1)?)?;
            for _ in 0..n {
                push(fp, fp_arg(io, 2)?)?;
            }
            Ok(())
        }
        26 => {
            non_topographical_increments(fp, io, 1)?;
            let n = bitvar(io, 2)?;
            for _ in 0..n {
                push(fp, fp_arg(io, 3)?)?;
            }
            Ok(())
        }
        27 => {
            pop(fp, 1)?;
            inc_last(fp, 1)
        }
        28 => {
            pop(fp, 1)?;
            inc_last(fp, fp_arg(io, 0)? + 1)
        }
        29 => {
            pop(fp, fp.last)?;
            inc_last(fp, 1)
        }
        30 => {
            pop(fp, fp.last)?;
            inc_last(fp, fp_arg(io, 0)? + 1)
        }
        31 => {
            pop(fp, fp.last)?;
            inc_last(fp, bits(io, 0, 3)? + 1)
        }
        32 => {
            pop(fp, fp.last)?;
            inc_last(fp, bits(io, 0, 6)? + 1)
        }
        33 => {
            pop(fp, fp_arg(io, 2)? as usize)?;
            inc_last(fp, 1)
        }
        34 => {
            pop(fp, fp_arg(io, 2)? as usize)?;
            inc_last(fp, varint32(io, 3)?)
        }
        35 => {
            pop(fp, fp_arg(io, 2)? as usize)?;
            non_topographical_increments(fp, io, 0)
        }
        36 => non_topographical_increments(fp, io, 0),
        37 => {
            let parent = fp.last.checked_sub(1).ok_or(WalkError::BadFieldPath)?;
            inc_at(fp, parent, 1)
        }
        38 => {
            for i in 0..=fp.last {
                if io.bits(argument_site(0), 1)? == 1 {
                    inc_at(fp, i, bits(io, 1, 4)? - 7)?;
                }
            }
            Ok(())
        }
        _ => Err(WalkError::BadFieldOp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::bits::{BitWriter, Join, SELECTOR, Source};

    struct ScriptedOpWithPseudoRandomArguments {
        op: usize,
        rng: u64,
    }

    impl Source for &mut ScriptedOpWithPseudoRandomArguments {
        fn take(&mut self, site: Site) -> Result<u64, WalkError> {
            if site.group == 1 {
                return Ok(self.op as u64);
            }
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            Ok(match site.part & SELECTOR {
                0 => self.rng % 3,
                _ => self.rng % 2,
            })
        }
    }

    #[test]
    fn every_op_code_decodes_whatever_follows_it_and_is_cut_short_without_its_last_bit() {
        for op in 0..=FINISH {
            let (code, len) = op_code(op).expect("code");
            for follow in [0u64, u64::MAX, 0x5a5a_5a5a, 0xa5a5_a5a5] {
                let next_bits = (code | follow << len) & 0xffff_ffff;
                assert_eq!(decode_op(next_bits, 32), Ok((op, len)), "op {op}");
                assert_eq!(decode_op(code, len), Ok((op, len)), "op {op}");
                assert_eq!(
                    decode_op(code & ((1 << (len - 1)) - 1), len - 1),
                    Err(WalkError::Truncated),
                    "op {op}"
                );
            }
        }
    }

    #[test]
    fn random_op_sequences_we_write_give_the_vendored_reader_the_same_paths() {
        let mut covered = [false; 40];
        for seed in 1..2000u64 {
            let mut script = ScriptedOpWithPseudoRandomArguments {
                op: 0,
                rng: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1,
            };
            let mut ours = Vec::new();
            let mut fp = FieldPath::default();
            let mut out = BitWriter::default();
            for step in 0..12 {
                let op = match step {
                    0 => 0,
                    _ => (script.rng as usize >> 7) % FINISH,
                };
                script.op = op;
                let mut join = Join::new(&mut script);
                let mut next = fp;
                let ok = join.field_op(Site::new(1, 0)).is_ok()
                    && apply(op, &mut next, &mut join, Site::new(2, 0)).is_ok()
                    && next.data[0] >= 0;
                if ok {
                    let bits = std::mem::take(&mut join.out);
                    let bytes_len = bits.bit_len();
                    let bytes = {
                        let mut padded = bits;
                        padded.push(0, ((8 - bytes_len % 8) % 8) as u32);
                        padded.into_bytes().expect("bytes")
                    };
                    (0..bytes_len)
                        .for_each(|i| out.push(u64::from(bytes[i / 8] >> (i % 8) & 1), 1));
                    fp = next;
                    ours.push(fp);
                    covered[op] = true;
                }
                script.rng ^= script.rng << 13;
                script.rng ^= script.rng >> 7;
                script.rng ^= script.rng << 17;
            }
            let (code, len) = op_code(FINISH).expect("finish code");
            out.push(code, len);
            out.push(0, ((8 - out.bit_len() % 8) % 8) as u32);
            let data = out.into_bytes().expect("bytes");
            let mut theirs = Vec::new();
            pbdems2::entity::field_path::read_field_paths(
                &mut pbdems2::io::BitReader::new(&data),
                &mut theirs,
            )
            .expect("vendored reader");
            let key = |fp: &FieldPath| (fp.data, fp.last);
            assert_eq!(
                ours.iter().map(key).collect::<Vec<_>>(),
                theirs.iter().map(key).collect::<Vec<_>>(),
                "seed {seed}"
            );
        }
        let missing: Vec<usize> = (0..FINISH).filter(|&op| !covered[op]).collect();
        assert!(missing.is_empty(), "ops never exercised: {missing:?}");
    }
}
