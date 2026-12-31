use super::*;
use rune::text::SystemTextEngine;

const TEXTS: [&str; 5] = [
    "The quick brown fox",
    "中文混排 text 日本語 한국어",
    "a😀b",
    "שלום world",
    "",
];

fn styles() -> Vec<SystemFontStyle<'static>> {
    let mut styles = Vec::new();
    for family in [
        SystemFontFamily::Sans,
        SystemFontFamily::Monospace,
        SystemFontFamily::Named("Georgia"),
        SystemFontFamily::Named("Helvetica"),
    ] {
        for (size, weight, italic) in [(12., 400, false), (17.5, 700, false), (40., 550, true)] {
            let mut style = SystemFontStyle::new(size).with_family(family);
            style.weight = weight;
            style.italic = italic;
            styles.push(style);
        }
    }
    styles
}

/// 换用自己的引擎只为修正字体去重，字形、位置和像素必须与 Rune 的引擎完全相同。
#[test]
fn glyphs_and_pixels_match_the_rune_engine() {
    let mut ours = MacTextEngine::new().expect("engine");
    let mut rune = SystemTextEngine::new().expect("rune engine");
    for style in styles() {
        for text in TEXTS {
            // CoreText 在进程内第一次回退时可能选另一款苹方，之后结果才稳定。先预热再比较。
            SystemTextEngine::new()
                .expect("warm-up engine")
                .shape_line(text, style);
            let mut mine = ours.shape_line(text, style).expect("line");
            let theirs = rune.shape_line(text, style).expect("rune line");
            assert_eq!(mine.glyphs.len(), theirs.glyphs.len(), "{text} {style:?}");
            for (a, b) in mine.glyphs.iter_mut().zip(&theirs.glyphs) {
                let pixels = ours.rasterize_placement(a, style.size_px);
                let expected = rune.rasterize_placement(b, style.size_px);
                // Rune 的引擎只有灰度，彩色字形另行测试。
                if !text.contains('😀') {
                    assert_eq!(pixels, expected, "{text} {style:?}");
                }
                a.font_id = b.font_id;
            }
            assert_eq!(mine, theirs, "{text} {style:?}");
        }
    }
}

#[test]
fn emoji_keep_their_colors() {
    let mut engine = MacTextEngine::new().expect("engine");
    let line = engine
        .shape_line("a😀", SystemFontStyle::new(32.))
        .expect("line");
    let [letter, face] = line.glyphs[..] else {
        panic!("{:?}", line.glyphs);
    };
    let letter = engine.rasterize_placement(&letter, 32.).expect("letter");
    assert_eq!(letter.pixels.len(), (letter.width * letter.height) as usize);
    let face = engine.rasterize_placement(&face, 32.).expect("emoji");
    assert_eq!(face.pixels.len(), (face.width * face.height * 4) as usize);
    let center = (face.height / 2 * face.width + face.width / 2) as usize * 4;
    let [r, g, b, a] = face.pixels[center..center + 4] else {
        unreachable!("four bytes");
    };
    assert!(a == 255 && r > 200 && g > 120 && b < 120, "{r} {g} {b} {a}");
}

#[test]
fn repeated_fallback_fonts_share_one_face() {
    let mut engine = MacTextEngine::new().expect("engine");
    let style = SystemFontStyle::new(14.).with_family(SystemFontFamily::Named("Georgia"));
    for i in 0..2000 {
        let text = format!("{} text", char::from_u32(0x4e00 + i).expect("ideograph"));
        let line = engine.shape_line(&text, style).expect("line");
        assert!(
            line.glyphs.iter().all(|glyph| glyph.glyph_id != 0),
            "{text}"
        );
    }
    assert!(engine.faces.len() < 32, "{} faces", engine.faces.len());
}

#[test]
fn text_survives_more_sizes_than_the_table_holds() {
    let mut engine = MacTextEngine::new().expect("engine");
    let sample = |engine: &mut MacTextEngine, size: f32| {
        let style = SystemFontStyle::new(size).with_family(SystemFontFamily::Named("Georgia"));
        let line = engine.shape_line("a", style).expect("line");
        let glyph = line.glyphs[0];
        let mask = engine.rasterize_placement(&glyph, size).expect("mask");
        (glyph.font_id, mask)
    };
    let (first, small) = sample(&mut engine, 10.);
    for i in 0..MAX_FACES + 50 {
        sample(&mut engine, 10. + i as f32 / 128.);
    }
    assert_eq!(engine.faces.len(), MAX_FACES);
    let (reused, large) = sample(&mut engine, 90.);
    assert_eq!(reused, first);
    assert!(large.height > small.height * 5);
    // 没见过的字体名不受上限影响。
    let style = SystemFontStyle::new(10.).with_family(SystemFontFamily::Named("Menlo"));
    let line = engine.shape_line("a", style).expect("line");
    assert_ne!(line.glyphs[0].font_id, first);
}
