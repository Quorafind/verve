//! Minimal zero-dependency OpenType `halt` / `vhal` table parser for CSS Text 4
//! `text-spacing-trim`.
//!
//! Supports both `GPOS` SinglePos (LookupType 1 Format 1/2 and LookupType 9 Extension Positioning,
//! required by Noto Sans CJK and similar large CJK fonts) and `GSUB` SingleSubst fallback
//! (LookupType 1 Format 1/2 and LookupType 7 Extension Substitution) combined with `hmtx`/`vmtx`.

use std::collections::HashMap;
use std::sync::Arc;

use verve_layout::GlyphHalt;

/// One parsed half-width adjustment in font design units.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct HaltEntry {
    glyph_id: u16,
    advance_delta: i16,
    offset_delta: i16,
}

#[derive(Clone, Copy, Debug)]
struct LocalizedGlyph {
    alternate: u16,
    advance_delta: i32,
}

/// Cached `halt` (horizontal) and `vhal` (vertical) half-width adjustment tables for one font face.
#[derive(Clone, Debug)]
pub(crate) struct HaltTable {
    units_per_em: u16,
    halt: HashMap<u16, HaltEntry>,
    vhal: HashMap<u16, HaltEntry>,
    vertical: HashMap<u16, u16>,
    localized: HashMap<[u8; 4], HashMap<u16, LocalizedGlyph>>,
    origins: HashMap<u16, Option<(u16, i32)>>,
}

/// Raw OpenType table slices borrowed from a font file or DirectWrite `TryGetFontTable`.
#[derive(Copy, Clone, Default)]
pub(crate) struct RawHaltTables<'a> {
    pub head: &'a [u8],
    pub hhea: Option<&'a [u8]>,
    pub hmtx: Option<&'a [u8]>,
    pub vhea: Option<&'a [u8]>,
    pub vmtx: Option<&'a [u8]>,
    pub gpos: Option<&'a [u8]>,
    pub gsub: Option<&'a [u8]>,
}

impl HaltTable {
    /// Parses `halt`/`vhal` tables from raw TTF/OTF/WOFF/WOFF2/TTC font bytes.
    pub(crate) fn from_font_bytes(bytes: &[u8]) -> Option<Self> {
        let unpacked: Arc<[u8]> = if matches!(bytes.get(..4), Some(b"wOFF" | b"wOF2")) {
            verve_dom::woff::unpack(Arc::from(bytes)).ok()?
        } else {
            Arc::from(bytes)
        };
        let tables = extract_sfnt_tables(&unpacked)?;
        let find = |tag: &[u8; 4]| {
            tables
                .iter()
                .find(|(t, _)| t == tag)
                .map(|(_, slice)| *slice)
        };
        let raw = RawHaltTables {
            head: find(b"head")?,
            hhea: find(b"hhea"),
            hmtx: find(b"hmtx"),
            vhea: find(b"vhea"),
            vmtx: find(b"vmtx"),
            gpos: find(b"GPOS"),
            gsub: find(b"GSUB"),
        };
        Self::from_tables(raw)
    }

    /// Parses `halt`/`vhal` tables from pre-extracted OpenType table slices.
    pub(crate) fn from_tables(raw: RawHaltTables<'_>) -> Option<Self> {
        let units_per_em = read_u16(raw.head, 18)?;
        if units_per_em == 0 {
            return None;
        }
        let mut halt = HashMap::new();
        let mut vhal = HashMap::new();
        let mut vertical = HashMap::new();
        let mut localized = HashMap::new();

        if let Some(gpos) = raw.gpos {
            parse_gpos_feature(gpos, *b"halt", false, &mut halt);
            parse_gpos_feature(gpos, *b"vhal", true, &mut vhal);
        }
        if let Some(gsub) = raw.gsub {
            visit_substitutions(gsub, *b"vert", |original, alternate| {
                vertical.entry(original).or_insert(alternate);
            });
            parse_gsub_feature(gsub, *b"halt", raw.hhea, raw.hmtx, units_per_em, &mut halt);
            parse_gsub_feature(gsub, *b"vhal", raw.vhea, raw.vmtx, units_per_em, &mut vhal);
            localized = parse_localizations(gsub, raw.hhea, raw.hmtx, units_per_em);
        }

        if halt.is_empty() && vhal.is_empty() && vertical.is_empty() && localized.is_empty() {
            return None;
        }
        let origins = localization_origins(&localized);
        Some(Self {
            units_per_em,
            halt,
            vhal,
            vertical,
            localized,
            origins,
        })
    }

    pub(crate) fn vertical_glyph(&self, glyph_id: u32) -> Option<u32> {
        let original = u16::try_from(glyph_id).ok()?;
        self.vertical.get(&original).copied().map(u32::from)
    }

    pub(crate) fn has_localization(&self, lang: [u8; 4]) -> bool {
        self.localized.contains_key(&lang)
    }

    pub(crate) fn localized_glyph(
        &self,
        glyph_id: u32,
        lang: [u8; 4],
        size: f32,
    ) -> Option<(u32, f32)> {
        let original = u16::try_from(glyph_id).ok()?;
        let language = self.localized.get(&lang)?;
        let (glyph, previous) = if let Some(glyph) = language.get(&original) {
            (glyph, 0)
        } else {
            // 平台可能已按系统语言替换过字形；只逆推唯一来源，并扣掉已有的进宽变化。
            let (nominal, previous) = (*self.origins.get(&original)?)?;
            (language.get(&nominal)?, previous)
        };
        if glyph.alternate == original {
            return None;
        }
        let delta = (glyph.advance_delta - previous) as f32 * size / f32::from(self.units_per_em);
        Some((u32::from(glyph.alternate), delta))
    }

    /// Queries the scaled half-width adjustment for `glyph_id` at `size` CSS pixels.
    pub(crate) fn query(&self, glyph_id: u16, size: f32, vertical: bool) -> Option<GlyphHalt> {
        let map = if vertical { &self.vhal } else { &self.halt };
        let entry = map.get(&glyph_id)?;
        let scale = size / f32::from(self.units_per_em);
        Some(GlyphHalt {
            glyph_id: u32::from(entry.glyph_id),
            advance_delta: f32::from(entry.advance_delta) * scale,
            // OpenType 的 YPlacement 向上为正，竖排行内坐标向下为正。
            offset_delta: f32::from(entry.offset_delta) * if vertical { -scale } else { scale },
        })
    }
}

/// Extracts table directory slices from a single SFNT font or the first face of a TTC collection.
fn extract_sfnt_tables(bytes: &[u8]) -> Option<Vec<([u8; 4], &[u8])>> {
    if let Some((_, tables)) = verve_dom::woff::sfnt_tables(bytes) {
        return Some(tables);
    }
    if bytes.get(..4) != Some(b"ttcf") {
        return None;
    }
    let num_fonts = read_u32(bytes, 8)?;
    if num_fonts == 0 {
        return None;
    }
    let face_offset = read_u32(bytes, 12)? as usize;
    let num_tables = usize::from(read_u16(bytes, face_offset.checked_add(4)?)?);
    let dir_start = face_offset.checked_add(12)?;
    let mut tables = Vec::with_capacity(num_tables);
    for i in 0..num_tables {
        let rec = dir_start.checked_add(i.checked_mul(16)?)?;
        let tag: [u8; 4] = bytes.get(rec..rec + 4)?.try_into().ok()?;
        let offset = read_u32(bytes, rec + 8)? as usize;
        let length = read_u32(bytes, rec + 12)? as usize;
        tables.push((tag, bytes.get(offset..offset.checked_add(length)?)?));
    }
    Some(tables)
}

#[inline]
fn read_u16(data: &[u8], at: usize) -> Option<u16> {
    let slice: [u8; 2] = data.get(at..at.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_be_bytes(slice))
}

#[inline]
fn read_i16(data: &[u8], at: usize) -> Option<i16> {
    let slice: [u8; 2] = data.get(at..at.checked_add(2)?)?.try_into().ok()?;
    Some(i16::from_be_bytes(slice))
}

#[inline]
fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    let slice: [u8; 4] = data.get(at..at.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_be_bytes(slice))
}

/// Collects sorted, deduplicated lookup indices referenced by every feature matching `tag`.
fn collect_feature_lookups(table: &[u8], tag: [u8; 4]) -> Vec<u16> {
    let Some(feat_list_off) = read_u16(table, 6).map(usize::from) else {
        return Vec::new();
    };
    let Some(feat_count) = read_u16(table, feat_list_off).map(usize::from) else {
        return Vec::new();
    };
    let mut lookups = Vec::new();
    for i in 0..feat_count {
        append_feature_lookups(table, feat_list_off, i, tag, &mut lookups);
    }
    lookups.sort_unstable();
    lookups.dedup();
    lookups
}

fn append_feature_lookups(
    table: &[u8],
    list: usize,
    index: usize,
    tag: [u8; 4],
    lookups: &mut Vec<u16>,
) {
    let record = list + 2 + index * 6;
    if table.get(record..record + 4) != Some(tag.as_slice()) {
        return;
    }
    let Some(offset) = read_u16(table, record + 4).map(|offset| list + usize::from(offset)) else {
        return;
    };
    let Some(count) = read_u16(table, offset + 2) else {
        return;
    };
    for index in 0..usize::from(count) {
        if let Some(lookup) = read_u16(table, offset + 4 + index * 2) {
            lookups.push(lookup);
        }
    }
}

fn language_localizations(table: &[u8]) -> Option<HashMap<[u8; 4], Option<Vec<u16>>>> {
    let script_list = usize::from(read_u16(table, 4)?);
    let feature_list = usize::from(read_u16(table, 6)?);
    let feature_count = read_u16(table, feature_list)?;
    let script_count = usize::from(read_u16(table, script_list)?);
    let mut languages = HashMap::new();
    for script_index in 0..script_count {
        let record = script_list + 2 + script_index * 6;
        let script = script_list + usize::from(read_u16(table, record + 4)?);
        let language_count = usize::from(read_u16(table, script + 2)?);
        for language_index in 0..language_count {
            let record = script + 4 + language_index * 6;
            let tag: [u8; 4] = table.get(record..record + 4)?.try_into().ok()?;
            let language = script + usize::from(read_u16(table, record + 4)?);
            let required = read_u16(table, language + 2)?;
            let count = usize::from(read_u16(table, language + 4)?);
            let indices = (0..count).map(|index| read_u16(table, language + 6 + index * 2));
            let mut lookups = Vec::new();
            for feature in std::iter::once(Some(required)).chain(indices).flatten() {
                if feature < feature_count {
                    append_feature_lookups(
                        table,
                        feature_list,
                        usize::from(feature),
                        *b"locl",
                        &mut lookups,
                    );
                }
            }
            lookups.sort_unstable();
            lookups.dedup();
            languages
                .entry(tag)
                .and_modify(|known: &mut Option<Vec<u16>>| {
                    if known.as_ref().is_some_and(|known| *known != lookups) {
                        *known = None;
                    }
                })
                .or_insert(Some(lookups));
        }
    }
    Some(languages)
}

fn localization_origins(
    localized: &HashMap<[u8; 4], HashMap<u16, LocalizedGlyph>>,
) -> HashMap<u16, Option<(u16, i32)>> {
    let mut origins = HashMap::new();
    for language in localized.values() {
        for (&original, glyph) in language {
            let entry = (original, glyph.advance_delta);
            origins
                .entry(glyph.alternate)
                .and_modify(|known| {
                    if *known != Some(entry) {
                        *known = None;
                    }
                })
                .or_insert(Some(entry));
        }
    }
    origins
}

fn parse_localizations(
    table: &[u8],
    hhea: Option<&[u8]>,
    hmtx: Option<&[u8]>,
    units_per_em: u16,
) -> HashMap<[u8; 4], HashMap<u16, LocalizedGlyph>> {
    let Some(languages) = language_localizations(table) else {
        return HashMap::new();
    };
    let mut localized = HashMap::new();
    for (language, lookups) in languages {
        let Some(lookups) = lookups else { continue };
        let mut substitutions = HashMap::new();
        for lookup in lookups.into_iter().rev() {
            let mut replacements = HashMap::new();
            visit_substitution_lookups(table, [lookup], |original, alternate| {
                let final_glyph = substitutions.get(&alternate).copied().unwrap_or(alternate);
                replacements.entry(original).or_insert(final_glyph);
            });
            substitutions.extend(replacements);
        }
        if !substitutions.is_empty() {
            localized.insert(
                language,
                substitutions
                    .into_iter()
                    .map(|(original, alternate)| {
                        let advance = metric_advance(hhea, hmtx, original, units_per_em);
                        let next = metric_advance(hhea, hmtx, alternate, units_per_em);
                        (
                            original,
                            LocalizedGlyph {
                                alternate,
                                advance_delta: i32::from(next) - i32::from(advance),
                            },
                        )
                    })
                    .collect(),
            );
        }
    }
    localized
}

/// Iterates over `(glyph_id, coverage_index)` pairs in an OpenType Coverage table (Format 1 & 2).
fn visit_coverage(data: &[u8], cov_off: usize, mut f: impl FnMut(u16, usize)) {
    let Some(format) = read_u16(data, cov_off) else {
        return;
    };
    match format {
        1 => {
            let Some(count) = read_u16(data, cov_off + 2).map(usize::from) else {
                return;
            };
            for i in 0..count {
                if let Some(gid) = read_u16(data, cov_off + 4 + i * 2) {
                    f(gid, i);
                }
            }
        }
        2 => {
            let Some(range_count) = read_u16(data, cov_off + 2).map(usize::from) else {
                return;
            };
            for i in 0..range_count {
                let rec = cov_off + 4 + i * 6;
                let (Some(start), Some(end), Some(start_cov)) = (
                    read_u16(data, rec),
                    read_u16(data, rec + 2),
                    read_u16(data, rec + 4).map(usize::from),
                ) else {
                    break;
                };
                if end < start {
                    continue;
                }
                for (delta, gid) in (start..=end).enumerate() {
                    f(gid, start_cov + delta);
                }
            }
        }
        _ => {}
    }
}

/// Parses a `GPOS` `ValueRecord` at `off`, returning `(advance_delta, offset_delta)` in design units.
fn read_value_record(data: &[u8], off: usize, fmt: u16, vertical: bool) -> Option<(i16, i16)> {
    let mut cur = off;
    let mut x_place = 0i16;
    let mut y_place = 0i16;
    let mut x_adv = 0i16;
    let mut y_adv = 0i16;
    if fmt & 0x0001 != 0 {
        x_place = read_i16(data, cur)?;
        cur += 2;
    }
    if fmt & 0x0002 != 0 {
        y_place = read_i16(data, cur)?;
        cur += 2;
    }
    if fmt & 0x0004 != 0 {
        x_adv = read_i16(data, cur)?;
        cur += 2;
    }
    if fmt & 0x0008 != 0 {
        y_adv = read_i16(data, cur)?;
    }
    if vertical {
        Some((y_adv, y_place))
    } else {
        Some((x_adv, x_place))
    }
}

fn value_record_size(fmt: u16) -> usize {
    (fmt & 0x00FF).count_ones() as usize * 2
}

fn parse_gpos_feature(
    gpos: &[u8],
    tag: [u8; 4],
    vertical: bool,
    out: &mut HashMap<u16, HaltEntry>,
) {
    let Some(lookup_list_off) = read_u16(gpos, 8).map(usize::from) else {
        return;
    };
    let Some(lookup_count) = read_u16(gpos, lookup_list_off).map(usize::from) else {
        return;
    };
    for lookup_idx in collect_feature_lookups(gpos, tag) {
        if usize::from(lookup_idx) >= lookup_count {
            continue;
        }
        let Some(rel) = read_u16(gpos, lookup_list_off + 2 + usize::from(lookup_idx) * 2) else {
            continue;
        };
        let lookup_off = lookup_list_off + usize::from(rel);
        let (Some(ltype), Some(sub_count)) = (
            read_u16(gpos, lookup_off),
            read_u16(gpos, lookup_off + 4).map(usize::from),
        ) else {
            continue;
        };
        for s in 0..sub_count {
            let Some(sub_rel) = read_u16(gpos, lookup_off + 6 + s * 2).map(usize::from) else {
                continue;
            };
            let sub_off = lookup_off + sub_rel;
            match ltype {
                1 => parse_single_pos(gpos, sub_off, vertical, out),
                9 => {
                    // Extension Positioning (LookupType 9) -> SinglePos (ext_type == 1)
                    if read_u16(gpos, sub_off) == Some(1)
                        && read_u16(gpos, sub_off + 2) == Some(1)
                        && let Some(ext_rel) = read_u32(gpos, sub_off + 4).map(|v| v as usize)
                        && let Some(target) = sub_off.checked_add(ext_rel)
                    {
                        parse_single_pos(gpos, target, vertical, out);
                    }
                }
                _ => {}
            }
        }
    }
}

fn parse_single_pos(
    gpos: &[u8],
    sub_off: usize,
    vertical: bool,
    out: &mut HashMap<u16, HaltEntry>,
) {
    let (Some(format), Some(cov_rel), Some(val_fmt)) = (
        read_u16(gpos, sub_off),
        read_u16(gpos, sub_off + 2).map(usize::from),
        read_u16(gpos, sub_off + 4),
    ) else {
        return;
    };
    let cov_off = sub_off + cov_rel;
    match format {
        1 => {
            let Some((adv, offset)) = read_value_record(gpos, sub_off + 6, val_fmt, vertical)
            else {
                return;
            };
            if adv < 0 {
                visit_coverage(gpos, cov_off, |gid, _| {
                    out.entry(gid).or_insert(HaltEntry {
                        glyph_id: gid,
                        advance_delta: adv,
                        offset_delta: offset,
                    });
                });
            }
        }
        2 => {
            let Some(val_count) = read_u16(gpos, sub_off + 6).map(usize::from) else {
                return;
            };
            let stride = value_record_size(val_fmt);
            let vals_start = sub_off + 8;
            visit_coverage(gpos, cov_off, |gid, cov_idx| {
                if cov_idx >= val_count {
                    return;
                }
                if let Some((adv, offset)) =
                    read_value_record(gpos, vals_start + cov_idx * stride, val_fmt, vertical)
                    && adv < 0
                {
                    out.entry(gid).or_insert(HaltEntry {
                        glyph_id: gid,
                        advance_delta: adv,
                        offset_delta: offset,
                    });
                }
            });
        }
        _ => {}
    }
}

/// Reads an advance width/height from `hmtx` or `vmtx` using `numberOfMetrics` from `hhea`/`vhea`.
fn metric_advance(hea: Option<&[u8]>, mtx: Option<&[u8]>, gid: u16, fallback: u16) -> u16 {
    let (Some(hea), Some(mtx)) = (hea, mtx) else {
        return fallback;
    };
    let Some(num_metrics) = read_u16(hea, 34).map(usize::from) else {
        return fallback;
    };
    if num_metrics == 0 {
        return fallback;
    }
    let idx = usize::from(gid).min(num_metrics - 1);
    read_u16(mtx, idx * 4).unwrap_or(fallback)
}

fn parse_gsub_feature(
    gsub: &[u8],
    tag: [u8; 4],
    hea: Option<&[u8]>,
    mtx: Option<&[u8]>,
    units_per_em: u16,
    out: &mut HashMap<u16, HaltEntry>,
) {
    visit_substitutions(gsub, tag, |gid, alt_gid| {
        if out.contains_key(&gid) {
            return;
        }
        let orig_adv = metric_advance(hea, mtx, gid, units_per_em);
        let alt_adv = metric_advance(hea, mtx, alt_gid, units_per_em);
        let delta = i32::from(alt_adv) - i32::from(orig_adv);
        if delta < 0
            && let Ok(delta_i16) = i16::try_from(delta)
        {
            out.insert(
                gid,
                HaltEntry {
                    glyph_id: alt_gid,
                    advance_delta: delta_i16,
                    offset_delta: 0,
                },
            );
        }
    });
}

fn visit_substitutions(gsub: &[u8], tag: [u8; 4], record: impl FnMut(u16, u16)) {
    visit_substitution_lookups(gsub, collect_feature_lookups(gsub, tag), record);
}

fn visit_substitution_lookups(
    gsub: &[u8],
    lookups: impl IntoIterator<Item = u16>,
    mut record: impl FnMut(u16, u16),
) {
    let Some(lookup_list_off) = read_u16(gsub, 8).map(usize::from) else {
        return;
    };
    let Some(lookup_count) = read_u16(gsub, lookup_list_off).map(usize::from) else {
        return;
    };
    for lookup_idx in lookups {
        if usize::from(lookup_idx) >= lookup_count {
            continue;
        }
        let Some(rel) = read_u16(gsub, lookup_list_off + 2 + usize::from(lookup_idx) * 2) else {
            continue;
        };
        let lookup_off = lookup_list_off + usize::from(rel);
        let (Some(ltype), Some(sub_count)) = (
            read_u16(gsub, lookup_off),
            read_u16(gsub, lookup_off + 4).map(usize::from),
        ) else {
            continue;
        };
        for s in 0..sub_count {
            let Some(sub_rel) = read_u16(gsub, lookup_off + 6 + s * 2).map(usize::from) else {
                continue;
            };
            let sub_off = lookup_off + sub_rel;
            match ltype {
                1 => parse_single_subst(gsub, sub_off, &mut record),
                7 => {
                    // Extension Substitution (LookupType 7) -> SingleSubst (ext_type == 1)
                    if read_u16(gsub, sub_off) == Some(1)
                        && read_u16(gsub, sub_off + 2) == Some(1)
                        && let Some(ext_rel) = read_u32(gsub, sub_off + 4).map(|v| v as usize)
                        && let Some(target) = sub_off.checked_add(ext_rel)
                    {
                        parse_single_subst(gsub, target, &mut record);
                    }
                }
                _ => {}
            }
        }
    }
}

fn parse_single_subst(gsub: &[u8], sub_off: usize, record: &mut impl FnMut(u16, u16)) {
    let (Some(format), Some(cov_rel)) = (
        read_u16(gsub, sub_off),
        read_u16(gsub, sub_off + 2).map(usize::from),
    ) else {
        return;
    };
    let cov_off = sub_off + cov_rel;
    match format {
        1 => {
            let Some(delta) = read_i16(gsub, sub_off + 4) else {
                return;
            };
            visit_coverage(gsub, cov_off, |gid, _| {
                let alt = gid.wrapping_add_signed(delta);
                record(gid, alt);
            });
        }
        2 => {
            let Some(count) = read_u16(gsub, sub_off + 4).map(usize::from) else {
                return;
            };
            visit_coverage(gsub, cov_off, |gid, cov_idx| {
                if cov_idx < count
                    && let Some(alt) = read_u16(gsub, sub_off + 6 + cov_idx * 2)
                {
                    record(gid, alt);
                }
            });
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_u16(buf: &mut Vec<u8>, v: u16) {
        buf.extend_from_slice(&v.to_be_bytes());
    }

    fn push_i16(buf: &mut Vec<u8>, v: i16) {
        buf.extend_from_slice(&v.to_be_bytes());
    }

    fn push_u32(buf: &mut Vec<u8>, v: u32) {
        buf.extend_from_slice(&v.to_be_bytes());
    }

    fn make_head(upem: u16) -> Vec<u8> {
        let mut head = vec![0u8; 54];
        head[18..20].copy_from_slice(&upem.to_be_bytes());
        head
    }

    fn make_hhea_hmtx(advances: &[u16]) -> (Vec<u8>, Vec<u8>) {
        let mut hhea = vec![0u8; 36];
        hhea[34..36].copy_from_slice(&(advances.len() as u16).to_be_bytes());
        let mut hmtx = Vec::with_capacity(advances.len() * 4);
        for &adv in advances {
            push_u16(&mut hmtx, adv);
            push_i16(&mut hmtx, 0);
        }
        (hhea, hmtx)
    }

    /// Builds a minimal GPOS/GSUB table with one feature (`tag`) pointing to lookup 0 (`ltype`)
    /// containing one subtable payload.
    fn make_layout_table(tag: [u8; 4], ltype: u16, subtable: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        // Header: version 1.0 (4B), scriptListOff=10, featureListOff=12, lookupListOff=28
        push_u32(&mut out, 0x0001_0000);
        push_u16(&mut out, 10);
        push_u16(&mut out, 12);
        push_u16(&mut out, 28);
        // ScriptList at 10 (empty, 2B)
        push_u16(&mut out, 0);
        // FeatureList at 12 (16B total -> ends at 28)
        push_u16(&mut out, 1); // featureCount
        out.extend_from_slice(&tag);
        push_u16(&mut out, 8); // featureOffset relative to FeatureList -> 20
        // Feature table at 20 (8B): params=0, lookupCount=1, lookupIndex=0, pad=0
        push_u16(&mut out, 0);
        push_u16(&mut out, 1);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        // LookupList at 28: count=1, lookup0 offset=4 (-> 32)
        push_u16(&mut out, 1);
        push_u16(&mut out, 4);
        // Lookup at 32: type, flag=0, subTableCount=1, subtable0 offset=8 (-> 40)
        push_u16(&mut out, ltype);
        push_u16(&mut out, 0);
        push_u16(&mut out, 1);
        push_u16(&mut out, 8);
        out.extend_from_slice(subtable);
        out
    }

    #[test]
    fn parses_gpos_single_pos_and_extension_lookup9() {
        let head = make_head(1000);
        // Build SinglePos Format 2 for gids 10 (open: xPlace=-500, xAdv=-500) and 11 (close: xPlace=0, xAdv=-500)
        let mut single_pos = Vec::new();
        push_u16(&mut single_pos, 2); // format 2
        push_u16(&mut single_pos, 16); // coverage offset (8 header + 2*4 value records)
        push_u16(&mut single_pos, 0x0005); // XPlacement | XAdvance
        push_u16(&mut single_pos, 2); // valueCount
        push_i16(&mut single_pos, -500);
        push_i16(&mut single_pos, -500);
        push_i16(&mut single_pos, 0);
        push_i16(&mut single_pos, -500);
        // Coverage Format 1 at offset 16: count=2, gids=[10, 11]
        push_u16(&mut single_pos, 1);
        push_u16(&mut single_pos, 2);
        push_u16(&mut single_pos, 10);
        push_u16(&mut single_pos, 11);

        // Wrap inside LookupType 9 Extension Positioning (8-byte header + single_pos)
        let mut ext = Vec::new();
        push_u16(&mut ext, 1); // format
        push_u16(&mut ext, 1); // extensionLookupType = SinglePos
        push_u32(&mut ext, 8); // extensionOffset
        ext.extend_from_slice(&single_pos);

        let gpos = make_layout_table(*b"halt", 9, &ext);
        let sfnt =
            verve_dom::woff::write_sfnt(0x0001_0000, vec![(*b"GPOS", gpos), (*b"head", head)])
                .expect("write synthetic sfnt");

        let parsed = HaltTable::from_font_bytes(&sfnt).expect("parse halt from sfnt");
        let open = parsed.query(10, 20., false).expect("gid 10");
        assert_eq!(open.glyph_id, 10);
        assert!((open.advance_delta + 10.).abs() < 0.01);
        assert!((open.offset_delta + 10.).abs() < 0.01);

        let close = parsed.query(11, 20., false).expect("gid 11");
        assert_eq!(close.glyph_id, 11);
        assert!((close.advance_delta + 10.).abs() < 0.01);
        assert!(close.offset_delta.abs() < 0.01);
        assert!(parsed.query(99, 20., false).is_none());
    }

    #[test]
    fn vertical_forms_use_their_own_positioning_before_half_width_adjustment() {
        let head = make_head(1000);
        let mut subst = Vec::new();
        for value in [2, 8, 1, 42, 1, 1, 10] {
            push_u16(&mut subst, value);
        }
        let mut position = Vec::new();
        for value in [1, 10, 0x000a, 500, -500, 1, 1, 42] {
            push_i16(&mut position, value);
        }
        let gpos = make_layout_table(*b"vhal", 1, &position);
        let gsub = make_layout_table(*b"vert", 1, &subst);
        let parsed = HaltTable::from_tables(RawHaltTables {
            head: &head,
            gsub: Some(&gsub),
            gpos: Some(&gpos),
            ..RawHaltTables::default()
        })
        .unwrap();
        assert_eq!(parsed.vertical_glyph(10), Some(42));
        assert_eq!(parsed.vertical_glyph(11), None);
        assert!(parsed.query(10, 20., true).is_none());
        assert!(parsed.query(42, 20., false).is_none());
        let adjusted = parsed.query(42, 20., true).unwrap();
        assert_eq!(adjusted.glyph_id, 42);
        assert_eq!(adjusted.advance_delta, -10.);
        assert_eq!(adjusted.offset_delta, -10.);

        let vrt2 = make_layout_table(*b"vrt2", 1, &subst);
        let without_vert = HaltTable::from_tables(RawHaltTables {
            head: &head,
            gsub: Some(&vrt2),
            gpos: Some(&gpos),
            ..RawHaltTables::default()
        })
        .unwrap();
        assert_eq!(without_vert.vertical_glyph(10), None);
    }

    #[test]
    fn localized_platform_glyph_uses_the_requested_language_only_once() {
        let variant = |alternate, advance_delta| LocalizedGlyph {
            alternate,
            advance_delta,
        };
        let localized = HashMap::from([
            (*b"JAN ", HashMap::from([(1, variant(2, -25))])),
            (*b"ZHS ", HashMap::from([(1, variant(3, 500))])),
            (*b"ZHT ", HashMap::from([(1, variant(4, 500))])),
            (*b"KOR ", HashMap::from([(5, variant(4, 250))])),
        ]);
        let table = HaltTable {
            units_per_em: 1000,
            halt: HashMap::new(),
            vhal: HashMap::new(),
            vertical: HashMap::new(),
            origins: localization_origins(&localized),
            localized,
        };
        assert_eq!(table.localized_glyph(3, *b"JAN ", 20.), Some((2, -10.5)));
        assert_eq!(table.localized_glyph(2, *b"JAN ", 20.), None);
        assert_eq!(table.localized_glyph(4, *b"JAN ", 20.), None);
        assert_eq!(table.localized_glyph(3, *b"KOR ", 20.), None);
    }

    #[test]
    fn locale_substitution_is_scoped_to_the_language_system_and_updates_advance() {
        let mut substitution = Vec::new();
        for value in [2, 8, 1, 2, 1, 1, 1] {
            push_u16(&mut substitution, value);
        }
        let mut gsub = make_layout_table(*b"locl", 1, &substitution);
        let script_list_offset = gsub.len() as u16;
        gsub[4..6].copy_from_slice(&script_list_offset.to_be_bytes());
        push_u16(&mut gsub, 1);
        gsub.extend_from_slice(b"hani");
        for value in [8, 0, 2] {
            push_u16(&mut gsub, value);
        }
        gsub.extend_from_slice(b"JAN ");
        push_u16(&mut gsub, 16);
        gsub.extend_from_slice(b"ZHS ");
        for value in [22, 0, u16::MAX, 0, 0, u16::MAX, 1, 0] {
            push_u16(&mut gsub, value);
        }

        let head = make_head(1000);
        let (hhea, hmtx) = make_hhea_hmtx(&[500, 500, 1000]);
        let parsed = HaltTable::from_tables(RawHaltTables {
            head: &head,
            hhea: Some(&hhea),
            hmtx: Some(&hmtx),
            gsub: Some(&gsub),
            ..RawHaltTables::default()
        })
        .unwrap();
        assert_eq!(parsed.localized_glyph(1, *b"ZHS ", 20.), Some((2, 10.)));
        assert_eq!(parsed.localized_glyph(2, *b"ZHS ", 20.), None);
        assert_eq!(parsed.localized_glyph(1, *b"JAN ", 20.), None);
        assert_eq!(parsed.localized_glyph(1, [0; 4], 20.), None);
    }

    #[test]
    fn parses_gsub_single_subst_fallback_with_hmtx() {
        let head = make_head(1000);
        // gid 0=500, gid 1=1000 (fullwidth), gid 2=500 (halfwidth replacement)
        let (hhea, hmtx) = make_hhea_hmtx(&[500, 1000, 500]);
        // SingleSubst Format 2: gid 1 -> gid 2
        let mut sub = Vec::new();
        push_u16(&mut sub, 2); // format 2
        push_u16(&mut sub, 8); // coverage offset
        push_u16(&mut sub, 1); // glyphCount
        push_u16(&mut sub, 2); // substituteGlyphIDs[0] = 2
        // Coverage Format 1 at offset 8: count=1, gid=1
        push_u16(&mut sub, 1);
        push_u16(&mut sub, 1);
        push_u16(&mut sub, 1);

        let gsub = make_layout_table(*b"halt", 1, &sub);
        let parsed = HaltTable::from_tables(RawHaltTables {
            head: &head,
            hhea: Some(&hhea),
            hmtx: Some(&hmtx),
            gsub: Some(&gsub),
            ..RawHaltTables::default()
        })
        .expect("parse gsub halt");

        let res = parsed.query(1, 16., false).expect("gid 1");
        assert_eq!(res.glyph_id, 2);
        assert!((res.advance_delta + 8.).abs() < 0.01);
        assert!(res.offset_delta.abs() < 0.01);
    }
}
