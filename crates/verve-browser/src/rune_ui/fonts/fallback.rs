//! Rune 的 Unix 非 Apple 后端一次只选一个字库，每个标量对应一个字形。
//! 只对这个后端补缺字，不拆 DirectWrite / CoreText 已完成的复杂塑形。

use rune::text::ShapedLine;
use std::sync::Arc;
use verve_layout::{Platform, fonts};

pub(super) fn families<'a>(
    primary: &str,
    names: impl Iterator<Item = &'a str>,
    lang: [u8; 4],
) -> Arc<[String]> {
    let language = match &lang {
        b"ZHT " | b"ZHH " => Some("zh-Hant"),
        b"JAN " => Some("ja"),
        b"KOR " => Some("ko"),
        _ => None,
    };
    let mut result: Vec<String> = Vec::new();
    // 布局通常已附加语言回退链。限制网页提供的名称数，同时为直接测量及长列表保留默认项。
    let defaults: Vec<&'a str> = fonts::fallback_chain(Platform::Linux, language);
    for name in names.take(15).chain(defaults) {
        if !primary.eq_ignore_ascii_case(name)
            && !result.iter().any(|s| s.eq_ignore_ascii_case(name))
        {
            result.push(name.to_ascii_lowercase());
        }
    }
    result.into()
}

pub(super) fn fill(
    mut line: ShapedLine,
    text: &str,
    families: &[String],
    mut shape: impl FnMut(&str, &str) -> Option<ShapedLine>,
) -> ShapedLine {
    for name in families {
        let Some(first) = line.glyphs.iter().position(|g| g.glyph_id == 0) else {
            break;
        };
        let last = line
            .glyphs
            .iter()
            .rposition(|g| g.glyph_id == 0)
            .unwrap_or(first);
        let start = line.glyphs[first].cluster;
        let tail = line.glyphs[last].cluster as usize;
        let Some(end) = text
            .get(tail..)
            .and_then(|s| s.chars().next())
            .map(|c| tail + c.len_utf8())
        else {
            break;
        };
        let Some(part) = text.get(start as usize..end) else {
            break;
        };
        let Some(candidate) = shape(part, name) else {
            continue;
        };
        let original = &mut line.glyphs[first..=last];
        if candidate.glyphs.len() != original.len() {
            continue;
        }
        let mut shift = 0.;
        let mut previous_end = None;
        for (glyph, other) in original.iter_mut().zip(candidate.glyphs) {
            glyph.x += shift;
            if glyph.glyph_id != 0
                || other.glyph_id == 0
                || Some(other.cluster) != glyph.cluster.checked_sub(start)
            {
                previous_end = None;
                continue;
            }
            // 只在连续采用同一个候选字体时保留该字体的字距调整。
            let kern = previous_end.map_or(0., |end: f32| other.x - end);
            previous_end = Some(other.x + other.advance);
            shift += kern + other.advance - glyph.advance;
            glyph.x += kern;
            glyph.font_id = other.font_id;
            glyph.glyph_id = other.glyph_id;
            glyph.em_size = other.em_size;
            glyph.advance = other.advance;
        }
        for glyph in &mut line.glyphs[last + 1..] {
            glyph.x += shift;
        }
        line.width += shift;
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::text::GlyphPlacement;

    fn line(font_id: u32, advance: f32, entries: &[(u32, u16)]) -> ShapedLine {
        let glyphs = entries
            .iter()
            .enumerate()
            .map(|(i, &(cluster, glyph_id))| GlyphPlacement {
                font_id,
                glyph_id,
                cluster,
                x: i as f32 * advance,
                y: 12.,
                advance,
                em_size: 16.,
            })
            .collect();
        ShapedLine {
            glyphs,
            width: entries.len() as f32 * advance,
            ..Default::default()
        }
    }

    #[test]
    fn respects_css_order_then_language_and_avoids_duplicates() {
        let names = families("Primary", ["Alt", "alt", "PRIMARY"].into_iter(), *b"JAN ");
        assert_eq!(names[0], "alt");
        assert_eq!(names[1], "noto sans cjk jp");
        assert_eq!(
            names.len(),
            1 + fonts::fallback_chain(Platform::Linux, Some("ja")).len()
        );
    }

    #[test]
    fn missing_subruns_keep_utf8_offsets_and_shift_following_glyphs() {
        let base = line(1, 6., &[(0, 1), (1, 0), (4, 0), (7, 2), (8, 0), (11, 3)]);
        let filled = fill(
            base,
            "A中文B語C",
            &["a".into(), "b".into(), "c".into()],
            |part, name| match name {
                "a" => {
                    assert_eq!(part, "中文B語");
                    let mut next = line(2, 14., &[(0, 3), (3, 4), (6, 5), (7, 0)]);
                    next.glyphs[1].x -= 1.;
                    Some(next)
                }
                "b" => {
                    assert_eq!(part, "語");
                    Some(line(3, 16., &[(0, 6)]))
                }
                _ => unreachable!("所有字形已经补齐"),
            },
        );
        let actual: Vec<_> = filled
            .glyphs
            .iter()
            .map(|g| (g.font_id, g.cluster, g.x))
            .collect();
        assert_eq!(
            actual,
            [
                (1, 0, 0.),
                (2, 1, 6.),
                (2, 4, 19.),
                (1, 7, 33.),
                (3, 8, 39.),
                (1, 11, 55.)
            ]
        );
        assert_eq!(filled.width, 61.);
    }

    #[test]
    fn unsupported_or_unavailable_fallback_preserves_notdef() {
        let base = line(1, 6., &[(0, 0)]);
        let filled = fill(base.clone(), "中", &["a".into(), "b".into()], |_, name| {
            (name == "b").then(|| line(2, 12., &[(0, 0)]))
        });
        assert_eq!(filled, base);
    }
}
