## Archive format

The format is experimental: format number 0, and an archive is only promised to be readable by the version of remcoder that wrote it. Keep the original replay.

Fixed-width integers are little-endian. A varint is unsigned LEB128 in its shortest form.

### File

| field | type | meaning |
|---|---|---|
| magic | 8 bytes | `REMCODER` |
| container version | u8 | `0`, the format number |
| sections | the rest | one after another; the last ends at the last byte of the file |

### Sections

| field | type | meaning |
|---|---|---|
| tag | u8 | which section; bit 7 set means a reader that does not know the tag may skip it |
| length | varint | payload length in bytes |
| payload | length bytes | |

| tag | section | payload |
|---|---|---|
| 1 | writer | version of the tool that wrote the archive, 1 to 64 printable ASCII bytes; shown by `info` |
| 2 | original | size of the original file in bytes as a varint, then its SHA-256 (32 bytes), checked after restoring |
| 3 | made | profile code (u8), then verified code (u8) |
| 4 | codecs | one entry per stage the level uses, see below |
| 5 | columns | the column table and the streams, see below |

| rule | |
|---|---|
| order | the writer section comes first, in every container version; the other known sections follow in tag order |
| required | all five known sections, each exactly once |
| unknown tag with bit 7 set | skipped, anywhere after the writer section |
| unknown tag with bit 7 clear | the archive is refused |
| length | never past the end of the file; nothing is allocated from a length |
| known payloads | exactly their fields, nothing after the last one |

### Codecs

| field | type |
|---|---|
| stage | u8 |
| id | varint |
| version | varint |

Entries are in stage order, and exactly the stages the level uses are present.

| stage | name | present | id | version |
|---|---|---|---|---|
| 0 | level | always | level code | `0`: the container walk, the snappy rebuild and the raw codec |
| 1 | message codec | levels 1 and 2 | `0`, fields | `0` |
| 2 | entity codec | level 2 | `0`, class fields | `0` |
| 3 | back end | always | method code | `0` |

### Refusals

All end with exit code 3.

| the archive | the writer section names | message |
|---|---|---|
| has an unknown container version, required section, stage, id or version | a newer version than this one | written by remcoder X, this is Y: upgrade to read it |
| the same | this version, an older one, or none readable | damaged |
| breaks any other rule above | any | damaged |

A version is newer when its MAJOR.MINOR.PATCH numbers are larger.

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
| 2 | packed without the verify pass: `pack` without `--verify` |

| method | name | streams |
|---|---|---|
| 0 | lzma | one stream per column |
| 1 | zstd grouped | the columns of one layer joined, up to 32 MiB of raw bytes per stream |

A single flipped bit in a code never gives another valid combination:

| code | guarded by |
|---|---|
| profile, verified | one bit each |
| level | the stages present must be exactly those of the level |
| method | it must go with the profile |
| stage | stage order and the stages of the level |

### Columns section

| field | type | meaning |
|---|---|---|
| table raw length | varint | |
| table stored length | varint | equal to the raw length if the table is stored as it is |
| table | bytes | compressed by the method of the back end unless stored as it is |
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
