use crate::varint;

pub mod column {
    use crate::columns::{ColumnKey, Layer};

    pub const HEADER: ColumnKey = ColumnKey::new(Layer::Container, 0);
    pub const COMMANDS: ColumnKey = ColumnKey::new(Layer::Container, 1);
    pub const TICK_DELTAS: ColumnKey = ColumnKey::new(Layer::Container, 2);
    pub const TAIL: ColumnKey = ColumnKey::new(Layer::Container, 3);
    pub const FALLBACK: ColumnKey = ColumnKey::new(Layer::Container, 4);
}

pub const MAGIC: &[u8; 8] = b"PBDEMS2\0";
const UNINTERPRETED_FILE_OFFSETS: usize = 2;
pub const HEADER_LEN: usize = MAGIC.len() + UNINTERPRETED_FILE_OFFSETS * size_of::<u32>();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command(pub u32);

impl Command {
    const SNAPPY_COMPRESSED_BIT: u32 = 64;

    pub const fn is_snappy(self) -> bool {
        self.0 & Self::SNAPPY_COMPRESSED_BIT != 0
    }

    pub const fn kind(self) -> u32 {
        self.0 & !Self::SNAPPY_COMPRESSED_BIT
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub command: Command,
    pub tick: u32,
    pub body: &'a [u8],
}

#[derive(Debug, PartialEq, Eq)]
pub struct Walk<'a> {
    pub header: &'a [u8],
    pub frames: Vec<Frame<'a>>,
    pub tail: &'a [u8],
}

pub fn walk(file: &[u8]) -> Walk<'_> {
    if file.len() < HEADER_LEN || !file.starts_with(MAGIC) {
        return Walk {
            header: &[],
            frames: Vec::new(),
            tail: file,
        };
    }
    let frames_and_ends: Vec<(Frame<'_>, usize)> =
        std::iter::successors(frame_and_end_at(file, HEADER_LEN), |(_, end)| {
            frame_and_end_at(file, *end)
        })
        .collect();
    let end = frames_and_ends.last().map_or(HEADER_LEN, |(_, end)| *end);
    Walk {
        header: &file[..HEADER_LEN],
        frames: frames_and_ends
            .into_iter()
            .map(|(frame, _)| frame)
            .collect(),
        tail: &file[end..],
    }
}

fn frame_and_end_at(file: &[u8], mut p: usize) -> Option<(Frame<'_>, usize)> {
    let command = Command(u32::try_from(varint::read(file, &mut p)?).ok()?);
    let tick = u32::try_from(varint::read(file, &mut p)?).ok()?;
    let size = usize::try_from(varint::read(file, &mut p)?).ok()?;
    let end = p.checked_add(size)?;
    let body = file.get(p..end)?;
    Some((
        Frame {
            command,
            tick,
            body,
        },
        end,
    ))
}

pub fn write_frame(out: &mut Vec<u8>, command: Command, tick: u32, body: &[u8]) {
    varint::write(out, u64::from(command.0));
    varint::write(out, u64::from(tick));
    varint::write(out, body.len() as u64);
    out.extend_from_slice(body);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_and_frame_ends(frames: &[(u32, u32, &[u8])]) -> (Vec<u8>, Vec<usize>) {
        let mut f = MAGIC.to_vec();
        f.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let mut ends = vec![f.len()];
        for &(command, tick, body) in frames {
            write_frame(&mut f, Command(command), tick, body);
            ends.push(f.len());
        }
        (f, ends)
    }

    fn frames<'a>(list: &[(u32, u32, &'a [u8])]) -> Vec<Frame<'a>> {
        list.iter()
            .map(|&(command, tick, body)| Frame {
                command: Command(command),
                tick,
                body,
            })
            .collect()
    }

    const BIG: [u8; 300] = [0xab; 300];
    const LIST: [(u32, u32, &[u8]); 4] = [
        (1, 0xffff_ffff, b"head"),
        (7 | 64, 0, &BIG),
        (7, 1, b""),
        (2, 200_000, b"end"),
    ];

    #[test]
    fn walks_every_frame_of_an_intact_file() {
        let (f, _) = file_and_frame_ends(&LIST);
        let w = walk(&f);
        assert_eq!(w.header, &f[..16]);
        assert_eq!(w.frames, frames(&LIST));
        assert!(w.tail.is_empty());
    }

    #[test]
    fn header_only_file_has_no_frames() {
        let (f, _) = file_and_frame_ends(&[]);
        assert_eq!(
            walk(&f),
            Walk {
                header: &f,
                frames: vec![],
                tail: &[]
            }
        );
    }

    #[test]
    fn every_cut_keeps_the_whole_frames_and_tails_the_rest() {
        let (f, ends) = file_and_frame_ends(&LIST);
        for cut in 0..f.len() {
            let w = walk(&f[..cut]);
            if cut < 16 {
                assert!(w.header.is_empty() && w.frames.is_empty());
                assert_eq!(w.tail, &f[..cut]);
                continue;
            }
            let whole = ends.iter().filter(|&&e| e <= cut).count() - 1;
            assert_eq!(w.frames, frames(&LIST[..whole]), "cut at {cut}");
            assert_eq!(w.tail, &f[ends[whole]..cut], "cut at {cut}");
        }
    }

    #[test]
    fn other_files_are_all_tail() {
        for f in [&b""[..], b"PBDEMS2", b"HL2DEMO\0 and then some more bytes"] {
            assert_eq!(
                walk(f),
                Walk {
                    header: &[],
                    frames: vec![],
                    tail: f
                }
            );
        }
    }

    #[test]
    fn a_varint_longer_than_its_shortest_form_ends_the_walk() {
        let (mut f, _) = file_and_frame_ends(&LIST[..1]);
        let good = f.len();
        let command_7_in_two_bytes_then_a_frame = [0x87, 0x00, 5, 1, b'x'];
        f.extend_from_slice(&command_7_in_two_bytes_then_a_frame);
        let w = walk(&f);
        assert_eq!(w.frames, frames(&LIST[..1]));
        assert_eq!(w.tail, &f[good..]);
    }

    #[test]
    fn a_command_or_tick_beyond_32_bits_ends_the_walk() {
        for wide in [
            [0xff, 0xff, 0xff, 0xff, 0x1f, 1, 0],
            [1, 0xff, 0xff, 0xff, 0xff, 0x1f, 0],
        ] {
            let (mut f, _) = file_and_frame_ends(&LIST[..2]);
            let good = f.len();
            f.extend_from_slice(&wide);
            let w = walk(&f);
            assert_eq!(w.frames, frames(&LIST[..2]));
            assert_eq!(w.tail, &f[good..]);
        }
    }

    #[test]
    fn command_splits_into_kind_and_compression_bit() {
        assert!(Command(71).is_snappy() && Command(71).kind() == 7);
        assert!(!Command(7).is_snappy() && Command(7).kind() == 7);
    }
}
