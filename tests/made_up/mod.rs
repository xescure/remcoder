use remcoder::container::{self, write_frame};
use remcoder::snappy;

struct DeterministicXorshift64Star(u64);

impl DeterministicXorshift64Star {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn runs_repeats_and_noise(rng: &mut DeterministicXorshift64Star, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 300);
    while out.len() < len {
        let n = 1 + rng.below(40);
        match rng.below(4) {
            0 => out.extend(std::iter::repeat_n(rng.next() as u8, n)),
            1 if !out.is_empty() => {
                let from = rng.below(out.len());
                for i in 0..n * 6 {
                    out.push(out[from + i % (out.len() - from)]);
                }
            }
            _ => out.extend((0..n).map(|_| rng.next() as u8)),
        }
    }
    out.truncate(len);
    out
}

fn valid_snappy_no_compressor_would_write(rng: &mut DeterministicXorshift64Star) -> Vec<u8> {
    let word: Vec<u8> = (0..8).map(|_| rng.next() as u8).collect();
    let length_24_padded_to_three_bytes: [u8; 3] = [0x80 | 24, 0x80, 0x00];
    let literal_of_8_with_two_length_bytes: [u8; 3] = [61 << 2, 7, 0];
    let copy_5_from_8_back_with_a_four_byte_offset: [u8; 5] = [(5 - 1) << 2 | 3, 8, 0, 0, 0];
    let literal_of_1_with_one_length_byte: [u8; 3] = [60 << 2, 0, b'!'];
    let copy_9_from_1_back_overlapping_its_output: [u8; 3] = [(9 - 1) << 2 | 2, 1, 0];
    let literal_of_1_right_after_a_copy: [u8; 2] = [0, b'?'];
    let mut s = length_24_padded_to_three_bytes.to_vec();
    s.extend_from_slice(&literal_of_8_with_two_length_bytes);
    s.extend_from_slice(&word);
    s.extend_from_slice(&copy_5_from_8_back_with_a_four_byte_offset);
    s.extend_from_slice(&literal_of_1_with_one_length_byte);
    s.extend_from_slice(&copy_9_from_1_back_overlapping_its_output);
    s.extend_from_slice(&literal_of_1_right_after_a_copy);
    s
}

fn invalid_snappy(rng: &mut DeterministicXorshift64Star) -> Vec<u8> {
    let copy_from_before_the_start = vec![5, 0, b'a', 1, 9];
    let literal_cut_off = vec![200, 1, 4 << 2, b'x', b'y'];
    let into_a_four_byte_offset_copy_with_nothing_to_copy_from = |b: u8| b | 3;
    match rng.below(3) {
        0 => copy_from_before_the_start,
        1 => literal_cut_off,
        _ => {
            let len = 50 + rng.below(100);
            runs_repeats_and_noise(rng, len)
                .into_iter()
                .map(into_a_four_byte_offset_copy_with_nothing_to_copy_from)
                .collect()
        }
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct FramesMade {
    pub frames: u64,
    pub snappy: u64,
    pub by_our_compressor: u64,
    pub by_the_snap_crate: u64,
    pub unusual: u64,
    pub broken: u64,
}

fn compressed(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    snappy::compress(raw, &mut out);
    out
}

fn size_of_several_64_kib_snappy_blocks(rng: &mut DeterministicXorshift64Star) -> usize {
    70_000 + rng.below(130_000)
}

pub fn made_up_replay() -> (Vec<u8>, FramesMade) {
    const SNAPPY: u32 = 64;
    const FRAMES: u32 = 600;
    const FRAMES_AT_TICK_MINUS_ONE: u32 = 6;
    const TICK_MINUS_ONE: u32 = u32::MAX;
    let mut rng = DeterministicXorshift64Star(0x00c0_ffee_1234_5678);
    let mut made = FramesMade::default();
    let mut file = container::MAGIC.to_vec();
    file.extend_from_slice(&[0x4e, 0x16, 0xa2, 0x03, 0x49, 0x16, 0xa2, 0x03]);
    for i in 0..FRAMES {
        let tick = if i < FRAMES_AT_TICK_MINUS_ONE {
            TICK_MINUS_ONE
        } else {
            (i - FRAMES_AT_TICK_MINUS_ONE) / 2
        };
        let size = match i % 50 {
            7 => size_of_several_64_kib_snappy_blocks(&mut rng),
            13 => 0,
            _ => rng.below(4000),
        };
        let raw = runs_repeats_and_noise(&mut rng, size);
        let (command, body) = match i % 12 {
            0 | 4 | 9 => (7, raw),
            3 | 10 => {
                made.by_the_snap_crate += 1;
                let other = snap::raw::Encoder::new().compress_vec(&raw).unwrap();
                (7 | SNAPPY, other)
            }
            6 => {
                made.unusual += 1;
                (8 | SNAPPY, valid_snappy_no_compressor_would_write(&mut rng))
            }
            11 if i % 24 == 11 => {
                made.broken += 1;
                (7 | SNAPPY, invalid_snappy(&mut rng))
            }
            _ => {
                made.by_our_compressor += 1;
                (if i % 2 == 0 { 7 } else { 8 } | SNAPPY, compressed(&raw))
            }
        };
        made.frames += 1;
        made.snappy += u64::from(command & SNAPPY != 0);
        write_frame(&mut file, container::Command(command), tick, &body);
    }
    (file, made)
}
