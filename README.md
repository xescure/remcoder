## Archive format

The format is experimental: format number 0, and an archive is only promised to be readable by the version of remcoder that wrote it. Keep the original replay.

Fixed-width integers are little-endian. A varint is unsigned LEB128 in its shortest form.

### Header

| field | type | meaning |
|---|---|---|
| magic | 8 bytes | `REMCODER` |
| format | u32 | `0` |
| codec | u8 length, then that many bytes | layout name, `experimental-columns-2`; another build refuses an archive whose codec differs |
| written by | u8 length, then that many bytes | version of the tool that wrote the archive, printable ASCII; shown by `info`, checked only for its form |
| level | u8 | level code |
| profile | u8 | profile code |
| verified | u8 | verified code |
| priors | u8 | `0`, none; the only value accepted |
| original size | u64 | size of the original file in bytes |
| original SHA-256 | 32 bytes | hash of the original file, checked after restoring |
| back end section | the rest | see below |

### Codes

| level | name | frame bodies stored as |
|---|---|---|
| 0 | raw | the bodies as they are |
| 1 | messages | messages split into fields |
| 2 | entities | messages split into fields, entity updates split per class and field |

| profile | name | method | compressor settings |
|---|---|---|---|
| 1 | light | 1 | zstd level 9 |
| 2 | balanced | 0 | LZMA with the settings of `xz -6` |
| 4 | max | 0 | LZMA with the settings of `xz -9e` |

| verified | meaning |
|---|---|
| 1 | restored and compared by `pack` before it was written |
| 2 | packed with `--no-verify` |

Profile and verified codes take one bit each, so a single flipped bit never turns one valid value into another. The profile must go with the method of the back end section.

| method | name | streams |
|---|---|---|
| 0 | lzma | one stream per column |
| 1 | zstd grouped | the columns of one layer joined, up to 32 MiB of raw bytes per stream |

### Back end section

| field | type | meaning |
|---|---|---|
| method | u8 | method code |
| table raw length | varint | |
| table stored length | varint | equal to the raw length if the table is stored as it is |
| table | bytes | compressed by the method unless stored as it is |
| streams | bytes | one after another, in table order |

The table is a varint count of columns, then one entry per column in key order (layer code, then id):

| field | type | meaning |
|---|---|---|
| layer | u8 | layer code |
| coding | u8 | coding code |
| id | varint | the column id, minus the previous entry's id if that entry has the same layer |
| items | varint | integers or bytes in the column, never 0 |
| raw length | varint | only for coding 1, varint; for the other codings it is items times width |
| stored length | varint | only with method 0: the length of this column's stream |

With method 1 the entries are followed by one varint per stream, its stored length. Streams follow from the entries: a new stream starts at each new layer and where the next column would take the stream past 32 MiB of raw bytes.

| layer | name |
|---|---|
| 0 | container |
| 1 | snappy |
| 2 | raw |
| 3 | message |
| 4 | entity |

| coding | name | width | values |
|---|---|---|---|
| 0 | bytes | 1 | a run of bytes |
| 1 | varint | | integers as varints |
| 2 | fixed 1 | 1 | integers, fixed width |
| 3 | fixed 2 | 2 | integers, fixed width |
| 4 | fixed 4 | 4 | integers, fixed width |
| 5 | fixed 8 | 8 | integers, fixed width |

### Streams

| method | stream stored as |
|---|---|
| any | as it is, when its stored length equals its raw length |
| 0 | raw LZMA without a header or an end marker: lc 3, lp 0, pb 2, dictionary the raw length rounded up to a power of two, between 4 KiB and 64 MiB |
| 1 | one zstd frame without checksum, content size or dictionary id; window log from the raw length rounded up to a power of two, between 10 and 27 |
