//! Fonts packed here by the formats' rules, unpacked, and read back with read-fonts: the
//! glyphs' points, the metrics and the tables must be the ones packed.

use std::io::Write;
use std::sync::Arc;

use super::*;

fn be16(value: i32) -> [u8; 2] {
    (value as u16).to_be_bytes()
}

/// A `UIntBase128`.
fn base128(mut value: u32) -> Vec<u8> {
    let mut out = vec![(value & 0x7F) as u8];
    value >>= 7;
    while value != 0 {
        out.insert(0, 0x80 | (value & 0x7F) as u8);
        value >>= 7;
    }
    out
}

fn head(long_offsets: bool) -> Vec<u8> {
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[50..52].copy_from_slice(&be16(i32::from(long_offsets)));
    head
}

fn hhea(metrics: u16) -> Vec<u8> {
    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[34..36].copy_from_slice(&metrics.to_be_bytes());
    hhea
}

fn maxp(glyphs: u16) -> Vec<u8> {
    let mut maxp = 0x0000_5000u32.to_be_bytes().to_vec();
    maxp.extend(glyphs.to_be_bytes());
    maxp
}

/// A point (x, y, on the curve), its flag and its bytes.
type Packed = ((i16, i16, bool), u8, &'static [u8]);

/// The points of glyph 1 (x, y, on the curve), and the flag and bytes each is packed as: one
/// point for each kind of WOFF2 triplet.
const POINTS: [Packed; 6] = [
    // dy only, 256 + 44, up.
    ((0, 300, true), 3, &[44]),
    // dx only, 512 + 188, left, off the curve.
    ((-700, 300, false), 0x80 | 14, &[188]),
    // dx and dy in a nibble each: +5, -20.
    ((-695, 280, true), 25, &[0x43]),
    // a byte each and a high part from the flag: +300, -700.
    ((-395, -420, true), 105, &[43, 187]),
    // twelve bits each: -2000, +1500.
    ((-2395, 1080, false), 0x80 | 122, &[0x7D, 0x05, 0xDC]),
    // sixteen bits each: +5000, -4000.
    ((2605, -2920, true), 125, &[0x13, 0x88, 0x0F, 0xA0]),
];

/// A transformed `glyf` of three glyphs: none, the simple glyph of [`POINTS`] (two contours,
/// 300 bytes of instructions, its contours overlapping), and a composite of it twice.
fn transformed_glyf() -> Vec<u8> {
    let contours: Vec<u8> = [0, 2, -1].iter().flat_map(|n| be16(*n)).collect();
    let points = vec![3, 3];
    let flags: Vec<u8> = POINTS.iter().map(|(_, flag, _)| *flag).collect();
    let mut glyphs: Vec<u8> = POINTS
        .iter()
        .flat_map(|(_, _, bytes)| bytes.iter())
        .copied()
        .collect();
    glyphs.extend([255, 47]); // 300 bytes of instructions: 253 + 47
    glyphs.push(2); // the composite's two
    let mut composites = Vec::new();
    // Glyph 1 at (10, 20), word arguments, scaled by a half, more to come.
    composites.extend(be16(0x0001 | 0x0002 | 0x0008 | 0x0020));
    composites.extend(be16(1));
    composites.extend(be16(10));
    composites.extend(be16(20));
    composites.extend(be16(0x2000));
    // Glyph 1 at (-3, 4), byte arguments, the glyph's instructions after it.
    composites.extend(be16(0x0002 | 0x0100));
    composites.extend(be16(1));
    composites.extend([(-3i8) as u8, 4]);
    let mut boxes = vec![0x20, 0, 0, 0]; // glyph 2 has its box written out
    [-100, -200, 300, 400]
        .iter()
        .for_each(|v| boxes.extend(be16(*v)));
    let mut instructions: Vec<u8> = (0..300).map(|i| i as u8).collect();
    instructions.extend([0xB0, 0x01]);
    let mut out = Vec::new();
    out.extend(be16(0));
    out.extend(be16(1)); // an overlap bitmap follows
    out.extend(be16(3));
    out.extend(be16(0)); // short offsets
    let streams = [
        &contours,
        &points,
        &flags,
        &glyphs,
        &composites,
        &boxes,
        &instructions,
    ];
    for stream in streams {
        out.extend((stream.len() as u32).to_be_bytes());
    }
    streams.iter().for_each(|stream| out.extend(*stream));
    out.push(0x40); // glyph 1 overlaps
    out
}

/// A WOFF2 file of `tables`: (tag, flags' transform version, the data, the size it unpacks to).
fn woff2_file(tables: &[([u8; 4], u8, Vec<u8>, u32)]) -> Vec<u8> {
    let mut directory = Vec::new();
    let mut stream = Vec::new();
    for (tag, version, data, size) in tables {
        let known = KNOWN_TAGS.iter().position(|t| *t == tag);
        directory.push(version << 6 | known.map_or(63, |at| at as u8));
        if known.is_none() {
            directory.extend(tag);
        }
        directory.extend(base128(*size));
        let transformed = if *tag == GLYF || *tag == LOCA {
            *version == 0
        } else {
            *version != 0
        };
        if transformed {
            directory.extend(base128(data.len() as u32));
        }
        stream.extend(data);
    }
    let mut packed = Vec::new();
    {
        let mut writer = brotli::CompressorWriter::new(&mut packed, 4096, 11, 22);
        writer.write_all(&stream).unwrap();
    }
    let mut out = b"wOF2".to_vec();
    out.extend(0x0001_0000u32.to_be_bytes());
    out.extend(0u32.to_be_bytes()); // length, not read
    out.extend((tables.len() as u16).to_be_bytes());
    out.extend([0, 0]);
    out.extend(0u32.to_be_bytes()); // totalSfntSize, not read
    out.extend((packed.len() as u32).to_be_bytes());
    out.extend([0; 24]);
    out.extend(directory);
    out.extend(packed);
    out
}

fn sample_woff2() -> Vec<u8> {
    let hmtx = {
        let mut hmtx = vec![3]; // every left side bearing is the glyph's xMin
        hmtx.extend(be16(500));
        hmtx.extend(be16(600));
        hmtx
    };
    woff2_file(&[
        (*b"head", 0, head(false), 54),
        (*b"hhea", 0, hhea(2), 36),
        (*b"maxp", 0, maxp(3), 6),
        (GLYF, 0, transformed_glyf(), 0),
        (LOCA, 0, Vec::new(), 8),
        (HMTX, 1, hmtx, 2 * 4 + 2),
        (*b"Zzzz", 0, b"a table of its own".to_vec(), 18),
    ])
}

/// The whole file's checksum, which the `head` adjustment makes the magic number, and each
/// table's against its directory entry.
fn assert_checksums(font: &[u8]) {
    assert_eq!(checksum(font), 0xB1B0_AFBA);
    let count = usize::from(u16::from_be_bytes([font[4], font[5]]));
    for record in font[12..12 + 16 * count].chunks(16) {
        let word = |at: usize| u32::from_be_bytes(record[at..at + 4].try_into().unwrap()) as usize;
        let mut data = font[word(8)..word(8) + word(12)].to_vec();
        if &record[..4] == b"head" {
            data[8..12].fill(0);
        }
        assert_eq!(checksum(&data) as usize, word(4), "{:?}", &record[..4]);
    }
}

#[cfg(feature = "canvas")]
#[test]
fn a_woff2_font_unpacks_to_the_glyphs_and_metrics_it_was_packed_from() {
    use skrifa::GlyphId;
    use skrifa::raw::tables::glyf::{Anchor, Glyph};
    use skrifa::raw::types::Tag;
    use skrifa::raw::{FontRef, TableProvider};

    let font = unpack(Arc::from(sample_woff2())).unwrap();
    assert_eq!(&font[..4], &[0, 1, 0, 0]);
    assert_checksums(&font);
    let font = FontRef::new(&font).unwrap();
    let glyf = font.glyf().unwrap();
    let loca = font.loca(None).unwrap();
    assert!(matches!(loca, skrifa::raw::tables::loca::Loca::Short(_)));
    assert!(loca.get_glyf(GlyphId::new(0), &glyf).unwrap().is_none());

    let Some(Glyph::Simple(simple)) = loca.get_glyf(GlyphId::new(1), &glyf).unwrap() else {
        panic!("glyph 1 is simple");
    };
    let ends: Vec<u16> = simple
        .end_pts_of_contours()
        .iter()
        .map(|e| e.get())
        .collect();
    assert_eq!(ends, [2, 5]);
    let points: Vec<(i16, i16, bool)> = simple.points().map(|p| (p.x, p.y, p.on_curve)).collect();
    let packed: Vec<(i16, i16, bool)> = POINTS.iter().map(|(point, _, _)| *point).collect();
    assert_eq!(points, packed);
    assert_eq!(
        [
            simple.x_min(),
            simple.y_min(),
            simple.x_max(),
            simple.y_max()
        ],
        [-2395, -2920, 2605, 1080],
        "a box not written out is the points'"
    );
    assert_eq!(
        simple.instructions(),
        (0..300).map(|i| i as u8).collect::<Vec<_>>()
    );
    assert!(simple.has_overlapping_contours());

    let Some(Glyph::Composite(composite)) = loca.get_glyf(GlyphId::new(2), &glyf).unwrap() else {
        panic!("glyph 2 is a composite");
    };
    assert_eq!(
        [
            composite.x_min(),
            composite.y_min(),
            composite.x_max(),
            composite.y_max()
        ],
        [-100, -200, 300, 400]
    );
    let components: Vec<_> = composite.components().collect();
    assert_eq!(components.len(), 2);
    assert!(components.iter().all(|c| c.glyph.to_u16() == 1));
    assert_eq!(components[0].anchor, Anchor::Offset { x: 10, y: 20 });
    assert_eq!(components[0].transform.xx.to_f32(), 0.5);
    assert_eq!(components[1].anchor, Anchor::Offset { x: -3, y: 4 });
    assert_eq!(composite.instructions(), Some(&[0xB0, 0x01][..]));

    let hmtx = font.hmtx().unwrap();
    let metrics: Vec<_> = (0..3)
        .map(|g| {
            let id = GlyphId::new(g);
            (hmtx.advance(id).unwrap(), hmtx.side_bearing(id).unwrap())
        })
        .collect();
    assert_eq!(metrics, [(500, 0), (600, -2395), (600, -100)]);
    let own = font.table_data(Tag::new(b"Zzzz")).unwrap();
    assert_eq!(own.as_bytes(), b"a table of its own");
}

#[test]
fn a_woff_font_unpacks_each_table_whether_compressed_or_not() {
    let tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"head", head(true)),
        (*b"name", b"stored as it is".to_vec()),
        (*b"post", b"repeated ".repeat(40)),
    ];
    let mut directory = Vec::new();
    let mut data = Vec::new();
    let start = 44 + 20 * tables.len();
    for (tag, table) in &tables {
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        zlib.write_all(table).unwrap();
        let zlib = zlib.finish().unwrap();
        // A table that does not get smaller is stored as it is.
        let stored = if zlib.len() < table.len() {
            zlib
        } else {
            table.clone()
        };
        directory.extend(tag);
        directory.extend(((start + data.len()) as u32).to_be_bytes());
        directory.extend((stored.len() as u32).to_be_bytes());
        directory.extend((table.len() as u32).to_be_bytes());
        directory.extend(checksum(table).to_be_bytes());
        data.extend(&stored);
        data.resize(data.len().next_multiple_of(4), 0);
    }
    let mut file = b"wOFF".to_vec();
    file.extend(0x0001_0000u32.to_be_bytes());
    file.extend(((start + data.len()) as u32).to_be_bytes());
    file.extend((tables.len() as u16).to_be_bytes());
    file.extend([0; 2 + 4 + 24]);
    file.extend(directory);
    file.extend(data);

    let font = unpack(Arc::from(file)).unwrap();
    assert_eq!(&*font, &sfnt(0x0001_0000, tables).unwrap()[..]);
    assert_checksums(&font);
}

#[test]
fn a_font_that_is_not_packed_passes_through() {
    let bytes: Arc<[u8]> = Arc::from(&b"\0\x01\0\0 an OpenType font"[..]);
    assert!(Arc::ptr_eq(&unpack(bytes.clone()).unwrap(), &bytes));
}

#[test]
fn a_broken_file_is_an_error_not_a_panic() {
    let file = sample_woff2();
    // Fewer than four bytes are not a WOFF file: they pass through for the text system to refuse.
    for end in 4..file.len() {
        assert!(unpack(Arc::from(&file[..end])).is_err(), "cut at {end}");
    }
    for at in 4..file.len() {
        for flip in [0x01, 0x80, 0xFF] {
            let mut broken = file.clone();
            broken[at] ^= flip;
            let _ = unpack(Arc::from(broken));
        }
    }
}

#[test]
fn numbers_read_as_the_format_writes_them() {
    let read = |bytes: &[u8]| Reader::new(bytes).base128();
    assert_eq!(read(&[0x3F]), Ok(63));
    assert_eq!(read(&[0x81, 0x00]), Ok(128));
    assert_eq!(read(&[0x8F, 0xFF, 0xFF, 0xFF, 0x7F]), Ok(u32::MAX));
    assert!(read(&[0x80, 0x01]).is_err(), "a leading zero");
    assert!(
        read(&[0x90, 0x80, 0x80, 0x80, 0x00]).is_err(),
        "past 32 bits"
    );
    assert!(
        read(&[0x81, 0x81, 0x81, 0x81, 0x81, 0x01]).is_err(),
        "six bytes"
    );
    let read = |bytes: &[u8]| Reader::new(bytes).u255();
    assert_eq!(read(&[252]), Ok(252));
    assert_eq!(read(&[255, 0]), Ok(253));
    assert_eq!(read(&[254, 0]), Ok(506));
    assert_eq!(read(&[253, 0x12, 0x34]), Ok(0x1234));
}
