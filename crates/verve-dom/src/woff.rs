//! WOFF and WOFF2, the compressed font files pages serve, unpacked into the OpenType (sfnt) file
//! the text system reads. Written from the W3C formats: WOFF 1.0 compresses each table with
//! zlib; WOFF 2.0 puts every table in one Brotli stream and stores `glyf`, `loca` and `hmtx`
//! transformed — the glyphs as streams of contour counts, flags and packed point moves — which
//! are rebuilt here as TrueType has them.
//!
//! The OpenType file's own tables are read and written here too ([`sfnt_tables`],
//! [`write_sfnt`]), for whoever changes one of them.

use std::fmt;
use std::io::Read;
use std::sync::Arc;

/// The most an unpacked font may hold: a page's fonts are far smaller, and a file that says
/// more is not believed.
const MAX_SIZE: usize = 64 << 20;

/// Why a WOFF file could not be unpacked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WoffError(&'static str);

impl fmt::Display for WoffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the font file is broken: {}", self.0)
    }
}

impl std::error::Error for WoffError {}

type Result<T> = std::result::Result<T, WoffError>;

/// The font `bytes` hold as an OpenType file: a WOFF or WOFF2 file unpacked, any other as it is
/// (the text system says whether it reads it).
pub fn unpack(bytes: Arc<[u8]>) -> Result<Arc<[u8]>> {
    match bytes.get(..4) {
        Some(b"wOFF") => woff1(&bytes).map(Arc::from),
        Some(b"wOF2") => woff2(&bytes).map(Arc::from),
        _ => Ok(bytes),
    }
}

// ─── Reading ────────────────────────────────────────────────────────────────────────────────

/// A cursor over big-endian data.
struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .at
            .checked_add(n)
            .filter(|end| *end <= self.data.len())
            .ok_or(WoffError("it ends too soon"))?;
        let taken = &self.data[self.at..end];
        self.at = end;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().expect("took N bytes"))
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    fn i16(&mut self) -> Result<i16> {
        Ok(i16::from_be_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.array()?))
    }

    /// A `UIntBase128`: seven bits a byte, most significant first, the high bit saying more
    /// follow; at most five bytes, no leading zeros, no more than 32 bits.
    fn base128(&mut self) -> Result<u32> {
        let mut value = 0u32;
        for at in 0..5 {
            let byte = self.u8()?;
            if at == 0 && byte == 0x80 {
                return Err(WoffError("a number starts with a zero"));
            }
            if value & 0xFE00_0000 != 0 {
                return Err(WoffError("a number is too large"));
            }
            value = (value << 7) | u32::from(byte & 0x7F);
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(WoffError("a number is too long"))
    }

    /// A `255UInt16`: one byte below 253; 253 says a 16-bit number follows, 254 and 255 that one
    /// more byte follows, plus 506 or 253.
    fn u255(&mut self) -> Result<u16> {
        Ok(match self.u8()? {
            253 => self.u16()?,
            254 => 506 + u16::from(self.u8()?),
            255 => 253 + u16::from(self.u8()?),
            small => u16::from(small),
        })
    }
}

fn inflate(packed: &[u8], size: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(size);
    flate2::read::ZlibDecoder::new(packed)
        .take(size as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| WoffError("a table's zlib data is broken"))?;
    (out.len() == size)
        .then_some(out)
        .ok_or(WoffError("a table unpacks to another size than it says"))
}

fn unbrotli(packed: &[u8], size: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(size);
    brotli_decompressor::Decompressor::new(packed, 4096)
        .take(size as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| WoffError("the Brotli stream is broken"))?;
    (out.len() == size)
        .then_some(out)
        .ok_or(WoffError("the tables unpack to another size than they say"))
}

// ─── Writing the OpenType file ──────────────────────────────────────────────────────────────

const HEAD: [u8; 4] = *b"head";

/// The OpenType checksum of `data`: its big-endian 32-bit words summed, the last padded with
/// zeros.
fn checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0u32, |sum, chunk| {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

/// `tables` written as an OpenType file of `flavor` (`0x00010000` for TrueType outlines, `OTTO`
/// for CFF): the table directory in tag order, each table on four bytes, the checksums and the
/// `head` table's adjustment worked out.
fn sfnt(flavor: u32, mut tables: Vec<([u8; 4], Vec<u8>)>) -> Result<Vec<u8>> {
    tables.sort_by_key(|(tag, _)| *tag);
    if tables.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(WoffError("a table is there twice"));
    }
    let count = u16::try_from(tables.len()).map_err(|_| WoffError("too many tables"))?;
    if count == 0 {
        return Err(WoffError("there are no tables"));
    }
    // The binary search fields: the largest power of two at most the count, times 16, its log,
    // and what the count has over it. They are 16 bits; a font with thousands of tables wraps.
    let power = 1u32 << (15 - count.leading_zeros());
    let size: usize = tables
        .iter()
        .map(|(_, data)| data.len().next_multiple_of(4))
        .sum();
    let mut out = Vec::with_capacity(12 + 16 * tables.len() + size);
    out.extend(flavor.to_be_bytes());
    out.extend(count.to_be_bytes());
    out.extend(((power * 16) as u16).to_be_bytes());
    out.extend((power.trailing_zeros() as u16).to_be_bytes());
    out.extend((((u32::from(count) - power) * 16) as u16).to_be_bytes());
    let mut offset = 12 + 16 * tables.len();
    let mut head_at = None;
    for (tag, data) in &mut tables {
        if *tag == HEAD {
            // The adjustment is worked out over the whole file with this word at zero.
            if let Some(adjustment) = data.get_mut(8..12) {
                adjustment.fill(0);
                head_at = Some(offset);
            }
        }
        out.extend(*tag);
        out.extend(checksum(data).to_be_bytes());
        out.extend((offset as u32).to_be_bytes());
        out.extend((data.len() as u32).to_be_bytes());
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in &tables {
        out.extend(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    if let Some(at) = head_at {
        let adjustment = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
        out[at + 8..at + 12].copy_from_slice(&adjustment.to_be_bytes());
    }
    Ok(out)
}

/// A font's flavor and its tables, each by its tag.
pub type SfntTables<'a> = (u32, Vec<([u8; 4], &'a [u8])>);

/// The tables of an OpenType file that holds one font: its flavor (what [`write_sfnt`] takes
/// back) and each table as its directory lists it. `None` for a collection or what is not a font.
pub fn sfnt_tables(bytes: &[u8]) -> Option<SfntTables<'_>> {
    let mut header = Reader::new(bytes);
    let flavor = header.u32().ok()?;
    if flavor == u32::from_be_bytes(*b"ttcf") || flavor == u32::from_be_bytes(*b"wOFF") {
        return None;
    }
    let count = header.u16().ok()?;
    header.take(6).ok()?;
    let mut tables = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let tag = header.array::<4>().ok()?;
        header.u32().ok()?; // checksum
        let offset = header.u32().ok()? as usize;
        let length = header.u32().ok()? as usize;
        tables.push((tag, bytes.get(offset..offset.checked_add(length)?)?));
    }
    Some((flavor, tables))
}

/// `tables` written as an OpenType file of `flavor`, the directory in tag order and every
/// checksum worked out.
pub fn write_sfnt(flavor: u32, tables: Vec<([u8; 4], Vec<u8>)>) -> Result<Vec<u8>> {
    sfnt(flavor, tables)
}

// ─── WOFF 1.0 ───────────────────────────────────────────────────────────────────────────────

fn woff1(data: &[u8]) -> Result<Vec<u8>> {
    let mut header = Reader::new(data);
    header.take(4)?;
    let flavor = header.u32()?;
    header.u32()?; // length
    let count = header.u16()?;
    header.u16()?; // reserved
    header.u32()?; // totalSfntSize
    header.take(2 + 2 + 4 * 5)?; // version, metadata, private data
    let mut tables = Vec::with_capacity(usize::from(count));
    let mut total = 0usize;
    for _ in 0..count {
        let tag = header.array::<4>()?;
        let offset = header.u32()? as usize;
        let packed_size = header.u32()? as usize;
        let size = header.u32()? as usize;
        header.u32()?; // origChecksum
        total = total.saturating_add(size);
        if total > MAX_SIZE {
            return Err(WoffError("the tables say they are too large"));
        }
        let packed = offset
            .checked_add(packed_size)
            .and_then(|end| data.get(offset..end))
            .ok_or(WoffError("a table lies outside the file"))?;
        let table = match packed_size.cmp(&size) {
            std::cmp::Ordering::Less => inflate(packed, size)?,
            std::cmp::Ordering::Equal => packed.to_vec(),
            std::cmp::Ordering::Greater => {
                return Err(WoffError("a table is larger packed than unpacked"));
            }
        };
        tables.push((tag, table));
    }
    sfnt(flavor, tables)
}

// ─── WOFF 2.0 ───────────────────────────────────────────────────────────────────────────────

const GLYF: [u8; 4] = *b"glyf";
const LOCA: [u8; 4] = *b"loca";
const HMTX: [u8; 4] = *b"hmtx";
const HHEA: [u8; 4] = *b"hhea";

/// The tags a table directory entry names by number (its flags' low six bits); 63 says the tag
/// is written out.
const KNOWN_TAGS: [&[u8; 4]; 63] = [
    b"cmap", b"head", b"hhea", b"hmtx", b"maxp", b"name", b"OS/2", b"post", b"cvt ", b"fpgm",
    b"glyf", b"loca", b"prep", b"CFF ", b"VORG", b"EBDT", b"EBLC", b"gasp", b"hdmx", b"kern",
    b"LTSH", b"PCLT", b"VDMX", b"vhea", b"vmtx", b"BASE", b"GDEF", b"GPOS", b"GSUB", b"EBSC",
    b"JSTF", b"MATH", b"CBDT", b"CBLC", b"COLR", b"CPAL", b"SVG ", b"sbix", b"acnt", b"avar",
    b"bdat", b"bloc", b"bsln", b"cvar", b"fdsc", b"feat", b"fmtx", b"fvar", b"gvar", b"hsty",
    b"just", b"lcar", b"mort", b"morx", b"opbd", b"prop", b"trak", b"Zapf", b"Silf", b"Glat",
    b"Gloc", b"Feat", b"Sill",
];

/// One table of a WOFF2 file's directory.
struct Entry {
    tag: [u8; 4],
    /// Whether it is stored transformed (`glyf`, `loca`, `hmtx`), not as the font has it.
    transformed: bool,
    /// Its size in the unpacked stream.
    stored: usize,
}

#[allow(clippy::too_many_lines)]
fn woff2(data: &[u8]) -> Result<Vec<u8>> {
    let mut header = Reader::new(data);
    header.take(4)?;
    let flavor = header.u32()?;
    if flavor == u32::from_be_bytes(*b"ttcf") {
        return Err(WoffError("font collections are not read"));
    }
    header.u32()?; // length
    let count = header.u16()?;
    header.u16()?; // reserved
    header.u32()?; // totalSfntSize
    let packed_size = header.u32()? as usize;
    header.take(2 + 2 + 4 * 5)?; // version, metadata, private data
    let mut entries = Vec::with_capacity(usize::from(count));
    let mut total = 0usize;
    for _ in 0..count {
        let flags = header.u8()?;
        let tag = match flags & 0x3F {
            63 => header.array::<4>()?,
            known => *KNOWN_TAGS[usize::from(known)],
        };
        let version = flags >> 6;
        let size = header.base128()? as usize;
        // `glyf` and `loca` are transformed unless their version is 3; the rest only when not 0.
        let transformed = if tag == GLYF || tag == LOCA {
            version == 0
        } else {
            version != 0
        };
        let stored = if transformed {
            header.base128()? as usize
        } else {
            size
        };
        total = total.saturating_add(stored.max(size));
        if total > MAX_SIZE {
            return Err(WoffError("the tables say they are too large"));
        }
        entries.push(Entry {
            tag,
            transformed,
            stored,
        });
    }
    let packed = header.take(packed_size)?;
    let stream_size = entries.iter().map(|entry| entry.stored).sum();
    let stream = unbrotli(packed, stream_size)?;
    let mut stored: Vec<([u8; 4], &[u8])> = Vec::with_capacity(entries.len());
    let mut at = 0;
    for entry in &entries {
        stored.push((entry.tag, &stream[at..at + entry.stored]));
        at += entry.stored;
    }
    let find = |tag: [u8; 4]| {
        stored
            .iter()
            .find(|(t, _)| *t == tag)
            .map(|(_, data)| *data)
    };
    let transformed = |tag: [u8; 4]| entries.iter().any(|e| e.tag == tag && e.transformed);
    if transformed(GLYF) != transformed(LOCA) {
        return Err(WoffError("glyf and loca are not transformed alike"));
    }
    let mut glyphs = match find(GLYF) {
        Some(glyf) if transformed(GLYF) => Some(rebuild_glyf(glyf)?),
        _ => None,
    };
    let mut tables = Vec::with_capacity(entries.len());
    for (entry, (tag, data)) in entries.iter().zip(&stored) {
        let table = match (*tag, &mut glyphs) {
            (GLYF, Some(glyphs)) => std::mem::take(&mut glyphs.glyf),
            (LOCA, Some(glyphs)) => std::mem::take(&mut glyphs.loca),
            (HMTX, glyphs) if entry.transformed => {
                let glyphs = glyphs
                    .as_ref()
                    .ok_or(WoffError("hmtx is transformed without glyf"))?;
                let hhea = find(HHEA).ok_or(WoffError("hmtx has no hhea"))?;
                rebuild_hmtx(data, hhea, &glyphs.x_mins)?
            }
            _ if entry.transformed => return Err(WoffError("a table's transform is unknown")),
            _ => data.to_vec(),
        };
        tables.push((*tag, table));
    }
    sfnt(flavor, tables)
}

/// What the `glyf` transform unpacks into: the `glyf` and `loca` tables, and each glyph's left
/// edge, which a transformed `hmtx` leaves out.
struct Glyphs {
    glyf: Vec<u8>,
    loca: Vec<u8>,
    x_mins: Vec<i16>,
}

/// Whether bit `at` of `bits` (most significant first) is set.
fn bit(bits: &[u8], at: usize) -> bool {
    bits.get(at / 8)
        .is_some_and(|byte| byte & (0x80 >> (at % 8)) != 0)
}

#[allow(clippy::too_many_lines)]
fn rebuild_glyf(data: &[u8]) -> Result<Glyphs> {
    let mut header = Reader::new(data);
    header.u16()?; // reserved
    let options = header.u16()?;
    let count = usize::from(header.u16()?);
    let long_offsets = header.u16()? != 0;
    let mut sizes = [0usize; 7];
    for size in &mut sizes {
        *size = header.u32()? as usize;
    }
    let mut contours = Reader::new(header.take(sizes[0])?);
    let mut points = Reader::new(header.take(sizes[1])?);
    let mut flags = Reader::new(header.take(sizes[2])?);
    let mut glyph_data = Reader::new(header.take(sizes[3])?);
    let mut composites = Reader::new(header.take(sizes[4])?);
    let mut boxes = Reader::new(header.take(sizes[5])?);
    let mut instructions = Reader::new(header.take(sizes[6])?);
    let overlaps = if options & 1 != 0 {
        header.take(count.div_ceil(8))?
    } else {
        &[]
    };
    let explicit = boxes.take(count.div_ceil(32) * 4)?;
    let mut glyf = Vec::new();
    let mut offsets = Vec::with_capacity(count + 1);
    let mut x_mins = Vec::with_capacity(count);
    for glyph in 0..count {
        offsets.push(glyf.len());
        let has_box = bit(explicit, glyph);
        let contour_count = contours.i16()?;
        let x_min = match contour_count {
            0 if has_box => return Err(WoffError("an empty glyph has a box")),
            0 => 0,
            n if n < 0 => {
                if !has_box {
                    return Err(WoffError("a composite glyph has no box"));
                }
                let bbox = [boxes.i16()?, boxes.i16()?, boxes.i16()?, boxes.i16()?];
                let (components, instructed) = components(&mut composites)?;
                glyf.extend((-1i16).to_be_bytes());
                bbox.iter().for_each(|v| glyf.extend(v.to_be_bytes()));
                glyf.extend(components);
                if instructed {
                    let length = glyph_data.u255()?;
                    glyf.extend(length.to_be_bytes());
                    glyf.extend(instructions.take(usize::from(length))?);
                }
                bbox[0]
            }
            n => {
                let mut ends = Vec::with_capacity(n as usize);
                let mut total = 0usize;
                for _ in 0..n {
                    total += usize::from(points.u255()?);
                    let end = total
                        .checked_sub(1)
                        .and_then(|end| u16::try_from(end).ok())
                        .ok_or(WoffError("a contour has no points, or too many"))?;
                    ends.push(end);
                }
                // Each point has a flag byte: a count past them is not believed.
                if total > flags.data.len() - flags.at {
                    return Err(WoffError("a glyph has more points than flags"));
                }
                let mut moved = Vec::with_capacity(total);
                let (mut x, mut y) = (0i32, 0i32);
                for _ in 0..total {
                    let (dx, dy, on_curve) = triplet(flags.u8()?, &mut glyph_data)?;
                    x = x.saturating_add(dx);
                    y = y.saturating_add(dy);
                    moved.push((x, y, on_curve));
                }
                let length = usize::from(glyph_data.u255()?);
                let code = instructions.take(length)?;
                let bbox = if has_box {
                    [boxes.i16()?, boxes.i16()?, boxes.i16()?, boxes.i16()?]
                } else {
                    bounds(&moved)
                };
                let overlap = bit(overlaps, glyph);
                write_simple(&mut glyf, &ends, code, &moved, bbox, overlap);
                bbox[0]
            }
        };
        x_mins.push(x_min);
        glyf.resize(glyf.len().next_multiple_of(4), 0);
    }
    offsets.push(glyf.len());
    let mut loca = Vec::with_capacity(offsets.len() * 4);
    for offset in offsets {
        if long_offsets {
            loca.extend((offset as u32).to_be_bytes());
        } else {
            let half =
                u16::try_from(offset / 2).map_err(|_| WoffError("short offsets overflow"))?;
            loca.extend(half.to_be_bytes());
        }
    }
    Ok(Glyphs { glyf, loca, x_mins })
}

/// The components of a composite glyph as `glyf` has them, and whether they carry instructions.
fn components<'a>(stream: &mut Reader<'a>) -> Result<(&'a [u8], bool)> {
    const WORDS: u16 = 0x0001;
    const SCALE: u16 = 0x0008;
    const MORE: u16 = 0x0020;
    const XY_SCALE: u16 = 0x0040;
    const TWO_BY_TWO: u16 = 0x0080;
    const INSTRUCTIONS: u16 = 0x0100;
    let start = stream.at;
    let mut instructed = false;
    loop {
        let flags = stream.u16()?;
        stream.u16()?; // the glyph
        let arguments = if flags & WORDS != 0 { 4 } else { 2 };
        let transform = if flags & SCALE != 0 {
            2
        } else if flags & XY_SCALE != 0 {
            4
        } else if flags & TWO_BY_TWO != 0 {
            8
        } else {
            0
        };
        stream.take(arguments + transform)?;
        instructed |= flags & INSTRUCTIONS != 0;
        if flags & MORE == 0 {
            return Ok((&stream.data[start..stream.at], instructed));
        }
    }
}

/// A point's move from the one before it, as a WOFF2 triplet encodes it, and whether it is on
/// the curve. The flag's low seven bits say how many bytes of `stream` the move takes and how
/// they split between x and y; its two lowest bits are the signs.
fn triplet(flag: u8, stream: &mut Reader) -> Result<(i32, i32, bool)> {
    let on_curve = flag & 0x80 == 0;
    let class = i32::from(flag & 0x7F);
    let signed = |bits: i32, value: i32| if bits & 1 != 0 { value } else { -value };
    let mut byte = || stream.u8().map(i32::from);
    let (dx, dy) = match class {
        0..10 => (0, signed(class, ((class & 14) << 7) + byte()?)),
        10..20 => (signed(class, (((class - 10) & 14) << 7) + byte()?), 0),
        20..84 => {
            let base = class - 20;
            let both = byte()?;
            (
                signed(class, 1 + (base & 0x30) + (both >> 4)),
                signed(class >> 1, 1 + ((base & 0x0C) << 2) + (both & 0x0F)),
            )
        }
        84..120 => {
            let base = class - 84;
            let (x, y) = (byte()?, byte()?);
            (
                signed(class, 1 + ((base / 12) << 8) + x),
                signed(class >> 1, 1 + (((base % 12) >> 2) << 8) + y),
            )
        }
        120..124 => {
            let (high, middle, low) = (byte()?, byte()?, byte()?);
            (
                signed(class, (high << 4) + (middle >> 4)),
                signed(class >> 1, ((middle & 0x0F) << 8) + low),
            )
        }
        _ => {
            let (x1, x2, y1, y2) = (byte()?, byte()?, byte()?, byte()?);
            (
                signed(class, (x1 << 8) + x2),
                signed(class >> 1, (y1 << 8) + y2),
            )
        }
    };
    Ok((dx, dy, on_curve))
}

/// The box of `points`: x and y least, then greatest.
fn bounds(points: &[(i32, i32, bool)]) -> [i16; 4] {
    let Some(&(x, y, _)) = points.first() else {
        return [0; 4];
    };
    let mut bbox = [x, y, x, y];
    for &(x, y, _) in points {
        bbox = [
            bbox[0].min(x),
            bbox[1].min(y),
            bbox[2].max(x),
            bbox[3].max(y),
        ];
    }
    bbox.map(|v| v as i16)
}

/// A simple glyph as `glyf` has it: its header and box, contour ends, instructions, then each
/// point's flag and its x and y moves, written as short as each fits.
fn write_simple(
    out: &mut Vec<u8>,
    ends: &[u16],
    instructions: &[u8],
    points: &[(i32, i32, bool)],
    bbox: [i16; 4],
    overlap: bool,
) {
    const ON_CURVE: u8 = 0x01;
    const X_SHORT: u8 = 0x02;
    const Y_SHORT: u8 = 0x04;
    const X_SAME_OR_POSITIVE: u8 = 0x10;
    const Y_SAME_OR_POSITIVE: u8 = 0x20;
    const OVERLAP_SIMPLE: u8 = 0x40;
    out.extend((ends.len() as i16).to_be_bytes());
    bbox.iter().for_each(|v| out.extend(v.to_be_bytes()));
    ends.iter().for_each(|end| out.extend(end.to_be_bytes()));
    out.extend((instructions.len() as u16).to_be_bytes());
    out.extend(instructions);
    // A move written in one byte (its sign in the flag), none when zero, else two.
    fn write(delta: i32, short: u8, same: u8, bytes: &mut Vec<u8>) -> u8 {
        if delta == 0 {
            same
        } else if delta.unsigned_abs() <= 255 {
            bytes.push(delta.unsigned_abs() as u8);
            short | if delta > 0 { same } else { 0 }
        } else {
            bytes.extend((delta as i16).to_be_bytes());
            0
        }
    }
    let mut flags = Vec::with_capacity(points.len());
    let (mut xs, mut ys) = (Vec::new(), Vec::new());
    let (mut last_x, mut last_y) = (0, 0);
    for (at, &(x, y, on_curve)) in points.iter().enumerate() {
        let mut flag = if on_curve { ON_CURVE } else { 0 };
        if at == 0 && overlap {
            flag |= OVERLAP_SIMPLE;
        }
        flag |= write(x.wrapping_sub(last_x), X_SHORT, X_SAME_OR_POSITIVE, &mut xs);
        flag |= write(y.wrapping_sub(last_y), Y_SHORT, Y_SAME_OR_POSITIVE, &mut ys);
        flags.push(flag);
        (last_x, last_y) = (x, y);
    }
    out.extend(flags);
    out.extend(xs);
    out.extend(ys);
}

/// `hmtx` from its transform: the advances as stored; the left side bearings the transform left
/// out are the glyphs' left edges.
fn rebuild_hmtx(data: &[u8], hhea: &[u8], x_mins: &[i16]) -> Result<Vec<u8>> {
    let metrics = hhea
        .get(34..36)
        .map(|n| usize::from(u16::from_be_bytes([n[0], n[1]])))
        .ok_or(WoffError("hhea is too short"))?;
    if metrics == 0 || metrics > x_mins.len() {
        return Err(WoffError("hhea counts more metrics than glyphs"));
    }
    let mut stream = Reader::new(data);
    let flags = stream.u8()?;
    let advances = (0..metrics)
        .map(|_| stream.u16())
        .collect::<Result<Vec<u16>>>()?;
    let mut bearings = |given: bool, glyphs: &[i16]| -> Result<Vec<i16>> {
        if given {
            glyphs.iter().map(|_| stream.i16()).collect()
        } else {
            Ok(glyphs.to_vec())
        }
    };
    let proportional = bearings(flags & 1 == 0, &x_mins[..metrics])?;
    let monospaced = bearings(flags & 2 == 0, &x_mins[metrics..])?;
    let mut out = Vec::with_capacity(metrics * 4 + monospaced.len() * 2);
    for (advance, bearing) in advances.iter().zip(&proportional) {
        out.extend(advance.to_be_bytes());
        out.extend(bearing.to_be_bytes());
    }
    monospaced.iter().for_each(|b| out.extend(b.to_be_bytes()));
    Ok(out)
}

#[cfg(test)]
mod tests;
