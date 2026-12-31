//! The family names a font file gives itself, read from its `name` table.
//!
//! GPUI registers a face under the family it names inside, not under the CSS alias a page gives
//! it, so the measurer needs that name. Reading it is a few bytes of an OpenType table, which
//! costs less than a font parser.

/// `name` table ids: the typographic family, and the family of the four-style group.
const TYPOGRAPHIC_FAMILY: u16 = 16;
const FAMILY: u16 = 1;
/// The Windows platform, whose strings are UTF-16BE, and US English among its languages.
const WINDOWS: u16 = 3;
const ENGLISH_US: u16 = 0x409;

fn be16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn be32(bytes: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize)
}

/// The offset of the table `tag` in the (first) font of `bytes`.
fn table(bytes: &[u8], tag: &[u8; 4]) -> Option<(usize, usize)> {
    let start = if bytes.get(..4)? == b"ttcf" {
        be32(bytes, 12)?
    } else {
        0
    };
    let count = usize::from(be16(bytes, start + 4)?);
    (0..count).find_map(|index| {
        let record = start + 12 + index * 16;
        (bytes.get(record..record + 4)? == tag)
            .then(|| Some((be32(bytes, record + 8)?, be32(bytes, record + 12)?)))?
    })
}

/// The family names of the font in `bytes`, the ones DirectWrite may know it by, most likely
/// first: the typographic family, then the style group's, each in US English before any other
/// language. Empty when the bytes are not an OpenType font with a name table.
pub fn family_names(bytes: &[u8]) -> Vec<String> {
    let Some((offset, length)) = table(bytes, b"name") else {
        return Vec::new();
    };
    let Some(name) = bytes.get(offset..offset.saturating_add(length).min(bytes.len())) else {
        return Vec::new();
    };
    let (Some(count), Some(strings)) = (be16(name, 2), be16(name, 4)) else {
        return Vec::new();
    };
    let mut found: Vec<(u16, bool, String)> = Vec::new();
    for index in 0..usize::from(count) {
        let record = 6 + index * 12;
        let field = |at: usize| be16(name, record + at);
        let (Some(platform), Some(language), Some(id), Some(size), Some(start)) =
            (field(0), field(4), field(6), field(8), field(10))
        else {
            break;
        };
        if platform != WINDOWS || (id != FAMILY && id != TYPOGRAPHIC_FAMILY) {
            continue;
        }
        let from = usize::from(strings) + usize::from(start);
        let Some(raw) = name.get(from..from + usize::from(size)) else {
            continue;
        };
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        found.push((id, language != ENGLISH_US, String::from_utf16_lossy(&units)));
    }
    // Typographic before group (16 > 1, so reversed), English before the rest.
    found.sort_by_key(|(id, other, _)| (std::cmp::Reverse(*id), *other));
    let mut names: Vec<String> = Vec::new();
    for (_, _, family) in found {
        if !family.is_empty() && !names.contains(&family) {
            names.push(family);
        }
    }
    names
}

/// The weight and slant the font in `bytes` says it has (its `OS/2` table): what picks it out
/// among the fonts of its family. 400 and upright when it does not say.
pub fn own_style(bytes: &[u8]) -> (f32, bool) {
    let Some((offset, _)) = table(bytes, b"OS/2") else {
        return (400., false);
    };
    let weight = be16(bytes, offset + 4)
        .filter(|weight| (1..=1000).contains(weight))
        .map_or(400., f32::from);
    // fsSelection: bit 0 italic, bit 9 oblique.
    let italic = be16(bytes, offset + 62).is_some_and(|selection| selection & 0x0201 != 0);
    (weight, italic)
}

/// `name` ids that say what family a font is in, or name the font after it: the family and the
/// full and PostScript names, and the typographic and WWS families with their styles.
const FAMILY_IDS: [u16; 7] = [1, FULL_NAME, POSTSCRIPT_NAME, 16, 17, 21, 22];
const FULL_NAME: u16 = 4;
const POSTSCRIPT_NAME: u16 = 6;
const SUBFAMILY: u16 = 2;
/// Unicode BMP, the encoding of Windows' strings.
const UNICODE_BMP: u16 = 1;

/// The names GPUI lets a font without an `m` pass by: it measures its own text by that letter, and
/// leaves out every other font that has none. On macOS it knows such a font by its full name, on
/// Linux by its PostScript name; on Windows it asks for no letter.
const FULL_NAME_WITHOUT_M: &str = "Segoe Fluent Icons";
const POSTSCRIPT_NAME_WITHOUT_M: &str = "SegoeFluentIcons";

/// The full and the PostScript name of a page's font of the family `family`: ones that let GPUI
/// load it whatever letters it has. An icon font has no letters, and most parts of a font split by
/// `unicode-range` have no `m`. GPUI tells the fonts of macOS apart by their PostScript names, so
/// there that name is the font's own.
fn names_that_load(family: &str) -> (&str, &str) {
    if cfg!(target_os = "macos") {
        (FULL_NAME_WITHOUT_M, family)
    } else if cfg!(target_os = "linux") {
        (family, POSTSCRIPT_NAME_WITHOUT_M)
    } else {
        (family, family)
    }
}

/// The font in `bytes` with `family` as its only family name: its `name` table's family becomes
/// `family`, its full and PostScript names those of [`names_that_load`], and the typographic and
/// WWS families go, so a text system that finds fonts by family finds this one by `family` and
/// nothing else does. Every other name (copyright, the names of a variable font's instances)
/// stays. `None` for a collection, bytes that are not an OpenType font, or names too long to
/// write back.
pub fn renamed(bytes: &[u8], family: &str) -> Option<Vec<u8>> {
    let (flavor, tables) = verve_dom::woff::sfnt_tables(bytes)?;
    // (platform, encoding, language, id, the string's bytes)
    let mut records: Vec<(u16, u16, u16, u16, Vec<u8>)> = Vec::new();
    if let Some((_, name)) = tables.iter().find(|(tag, _)| tag == b"name") {
        let count = usize::from(be16(name, 2)?);
        let strings = usize::from(be16(name, 4)?);
        for index in 0..count {
            let field = |at: usize| be16(name, 6 + index * 12 + at);
            let [platform, encoding, language, id, size, start] = [0, 2, 4, 6, 8, 10].map(field);
            let (Some(platform), Some(encoding), Some(language), Some(id)) =
                (platform, encoding, language, id)
            else {
                return None;
            };
            // A language given by tag (format 1) has no place in the format written here.
            if FAMILY_IDS.contains(&id) || language >= 0x8000 {
                continue;
            }
            let from = strings + usize::from(start?);
            let text = name.get(from..from + usize::from(size?))?;
            records.push((platform, encoding, language, id, text.to_vec()));
        }
    }
    let utf16 =
        |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_be_bytes).collect() };
    let (full, postscript) = names_that_load(family);
    for (id, name) in [
        (FAMILY, family),
        (FULL_NAME, full),
        (POSTSCRIPT_NAME, postscript),
    ] {
        records.push((WINDOWS, UNICODE_BMP, ENGLISH_US, id, utf16(name)));
    }
    if !records
        .iter()
        .any(|record| record.0 == WINDOWS && record.3 == SUBFAMILY)
    {
        records.push((
            WINDOWS,
            UNICODE_BMP,
            ENGLISH_US,
            SUBFAMILY,
            utf16("Regular"),
        ));
    }
    records.sort_by_key(|record| (record.0, record.1, record.2, record.3));
    let count = u16::try_from(records.len()).ok()?;
    let mut table = Vec::new();
    table.extend(0u16.to_be_bytes());
    table.extend(count.to_be_bytes());
    table.extend(u16::try_from(6 + 12 * records.len()).ok()?.to_be_bytes());
    let mut storage: Vec<u8> = Vec::new();
    for (platform, encoding, language, id, text) in &records {
        let start = u16::try_from(storage.len()).ok()?;
        let size = u16::try_from(text.len()).ok()?;
        for value in [*platform, *encoding, *language, *id, size, start] {
            table.extend(value.to_be_bytes());
        }
        storage.extend(text);
    }
    table.extend(storage);
    let mut tables: Vec<([u8; 4], Vec<u8>)> = tables
        .into_iter()
        .filter(|(tag, _)| tag != b"name")
        .map(|(tag, data)| (tag, data.to_vec()))
        .collect();
    tables.push((*b"name", table));
    verve_dom::woff::write_sfnt(flavor, tables).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_renamed_font_has_its_new_family_and_keeps_its_other_names() {
        let font = font_with(&[
            (3, ENGLISH_US, 1, "Brand"),
            (3, ENGLISH_US, 2, "Bold"),
            (3, ENGLISH_US, 16, "Brand Family"),
            (1, 0, 1, "Mac Brand"),
            (3, ENGLISH_US, 0, "Copyright"),
            (3, ENGLISH_US, 256, "Instance"),
        ]);
        let font = renamed(&font, "verve-face-1").expect("a font");
        assert_eq!(family_names(&font), ["verve-face-1"]);
        let (_, tables) = verve_dom::woff::sfnt_tables(&font).unwrap();
        let name = tables.iter().find(|(tag, _)| tag == b"name").unwrap().1;
        let text = String::from_utf8_lossy(name);
        let kept =
            |word: &str| text.contains(&word.chars().flat_map(|c| ['\0', c]).collect::<String>());
        assert!(kept("Copyright") && kept("Instance") && kept("Bold"));
        assert!(!kept("Brand Family") && !kept("Mac Brand"));
        assert!(renamed(b"ttcf and nothing else", "x").is_none());
    }

    #[test]
    fn a_font_says_its_weight_and_slant_in_its_os2_table() {
        let mut os2 = vec![0u8; 78];
        os2[4..6].copy_from_slice(&700u16.to_be_bytes());
        os2[62..64].copy_from_slice(&1u16.to_be_bytes());
        let font = verve_dom::woff::write_sfnt(0x0001_0000, vec![(*b"OS/2", os2)]).unwrap();
        assert_eq!(own_style(&font), (700., true));
        assert_eq!(own_style(&[0; 12]), (400., false));
    }

    /// A font of one table: `name`, with the records given as (platform, language, id, text).
    fn font_with(records: &[(u16, u16, u16, &str)]) -> Vec<u8> {
        let mut strings: Vec<u8> = Vec::new();
        let mut entries: Vec<u8> = Vec::new();
        for (platform, language, id, text) in records {
            let encoded: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
            for value in [
                *platform,
                1,
                *language,
                *id,
                encoded.len() as u16,
                strings.len() as u16,
            ] {
                entries.extend(value.to_be_bytes());
            }
            strings.extend(encoded);
        }
        let mut name: Vec<u8> = Vec::new();
        for value in [0u16, records.len() as u16, 6 + entries.len() as u16] {
            name.extend(value.to_be_bytes());
        }
        name.extend(entries);
        name.extend(strings);
        let mut font: Vec<u8> = vec![0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        font.extend(b"name");
        font.extend([0u8; 4]);
        font.extend(28u32.to_be_bytes());
        font.extend((name.len() as u32).to_be_bytes());
        font.extend(name);
        font
    }

    #[test]
    fn the_typographic_family_comes_before_the_groups_and_english_before_the_rest() {
        let font = font_with(&[
            (3, 0x804, 1, "微软雅黑"),
            (3, ENGLISH_US, 1, "Brand Light"),
            (1, 0, 1, "Mac Name"),
            (3, ENGLISH_US, 16, "Brand"),
        ]);
        assert_eq!(family_names(&font), ["Brand", "Brand Light", "微软雅黑"]);
    }

    #[test]
    fn bytes_that_are_no_font_have_no_names() {
        assert!(family_names(&[0; 16]).is_empty());
        assert!(family_names(b"").is_empty());
    }
}
