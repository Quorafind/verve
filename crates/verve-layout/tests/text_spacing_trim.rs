//! Integration tests for CSS Text 4 `text-spacing-trim` fullwidth CJK punctuation trimming.

mod common;

use common::on_page;
use verve_layout::PaintItem;

const RESET: &str = "<style>html,body{margin:0}</style>";

/// Test measurer with 0.5em ASCII advances and 1.0em fullwidth CJK advances (plus mock OpenType
/// `halt` substitution for `「` to verify glyph replacement and ink offset).
struct FullwidthCjkMeasurer;

impl verve_layout::TextMeasurer for FullwidthCjkMeasurer {
    fn for_page(self: std::sync::Arc<Self>) -> std::sync::Arc<dyn verve_layout::TextMeasurer> {
        self
    }

    fn resolve(
        &self,
        _families: &[String],
        request: verve_layout::FontRequest,
    ) -> verve_layout::FontKey {
        verve_layout::FontKey(request.weight.round() as u64)
    }

    fn metrics(&self, _font: verve_layout::FontKey, size: f32) -> verve_layout::FontMetrics {
        verve_layout::FontMetrics {
            ascent: size * 0.8,
            descent: size * 0.2,
            line_gap: 0.,
            x_height: size * 0.5,
            cap_height: size * 0.7,
        }
    }

    fn shape(
        &self,
        text: &str,
        font: verve_layout::FontKey,
        size: f32,
    ) -> std::sync::Arc<verve_layout::ShapedRun> {
        let mut x = 0.0_f32;
        let mut glyphs = Vec::new();
        for (byte, ch) in text.char_indices() {
            let adv = if ch.is_ascii() { size * 0.5 } else { size };
            glyphs.push(verve_layout::PlacedGlyph {
                id: u32::from(ch),
                x,
                byte: byte as u32,
                is_emoji: false,
                font,
            });
            x += adv;
        }
        std::sync::Arc::new(verve_layout::ShapedRun {
            font,
            size,
            width: x,
            glyphs: verve_layout::GlyphBuf::from_placed(&glyphs),
        })
    }

    fn vertical_forms(
        &self,
        glyphs: &verve_layout::GlyphBuf,
    ) -> Option<std::sync::Arc<verve_layout::GlyphBuf>> {
        let mut placed: Vec<_> = glyphs.iter().collect();
        for glyph in &mut placed {
            if glyph.id == u32::from('「') {
                glyph.id = 0xE002;
            }
            if glyph.id == u32::from('A') {
                glyph.id = 0xE003;
            }
        }
        Some(verve_layout::GlyphBuf::from_placed(&placed))
    }

    fn glyph_halt(
        &self,
        _font: verve_layout::FontKey,
        _glyph_font: verve_layout::FontKey,
        glyph_id: u32,
        size: f32,
        vertical: bool,
    ) -> Option<verve_layout::GlyphHalt> {
        if vertical && glyph_id == 0xE002 {
            Some(verve_layout::GlyphHalt {
                glyph_id,
                advance_delta: -0.5 * size,
                offset_delta: -0.25 * size,
            })
        } else if !vertical && glyph_id == u32::from('「') {
            Some(verve_layout::GlyphHalt {
                glyph_id: 0xE001,
                advance_delta: -0.5 * size,
                offset_delta: -0.5 * size,
            })
        } else {
            None
        }
    }
}

#[test]
fn explicit_upright_selects_vertical_forms_for_ascii_without_affecting_sideways_text() {
    on_page(|| {
        let laid = common::lay_out_with(
            r#"<style>
                div { font:20px/1 sans-serif; writing-mode:vertical-lr; height:100px }
                #upright { text-orientation:upright }
                #sideways, #override { text-orientation:sideways }
               </style>
               <div id="upright"><span id="inherited">A</span><span id="override">A</span></div>
               <div id="mixed">A</div>
               <div id="sideways">A</div>"#,
            "",
            std::sync::Arc::new(FullwidthCjkMeasurer),
        );
        for (id, expected) in [
            ("inherited", 0xE003),
            ("override", u32::from('A')),
            ("mixed", u32::from('A')),
            ("sideways", u32::from('A')),
        ] {
            let text = laid.snapshot.dom.children(laid.node(id))[0];
            let placed = laid.engine.display_list().items.iter().find_map(|item| {
                if let PaintItem::Glyphs {
                    node,
                    glyphs,
                    orientation,
                    ..
                } = item
                    && *node == text
                {
                    return Some((glyphs.iter().next()?.id, *orientation));
                }
                None
            });
            let orientation = if id == "inherited" {
                verve_layout::GlyphOrientation::VerticalUpright
            } else {
                verve_layout::GlyphOrientation::VerticalSideways
            };
            assert_eq!(placed, Some((expected, orientation)), "{id}");
        }
    });
}

#[test]
fn locale_controls_dot_and_colon_spacing_across_spans() {
    on_page(|| {
        let page = common::lay_out_with(
            r#"<style>div { font: 20px/1 sans-serif; display: inline-block }</style>
               <div lang="zh-CN" id="sc">国：<span>）</span>国</div>
               <div lang="zh-Hant" id="tc">国：<span>）</span>国</div>
               <div lang="ja" id="ja">国。<span>）</span>国</div>
               <div lang="zh-HK" id="hk">国。<span>）</span>国</div>"#,
            "",
            std::sync::Arc::new(FullwidthCjkMeasurer),
        );
        for (id, expected) in [("sc", 70.), ("tc", 80.), ("ja", 70.), ("hk", 80.)] {
            assert_eq!(page.rect(id)[2], expected, "{id}");
        }
    });
}

#[test]
fn chinese_opening_quote_wraps_before_trimming_without_changing_source_offsets() {
    on_page(|| {
        let page = common::lay_out_with(
            r#"<style>
                  div { font: 20px/1 sans-serif; width: 60px; text-spacing-trim: space-first }
               </style>
               <div lang="zh-Hans" id="soft">国国国“国</div>
               <div lang="zh-TW" id="forced">国国国<br>“国</div>"#,
            "",
            std::sync::Arc::new(FullwidthCjkMeasurer),
        );
        for (id, start, advance) in [("soft", 3, 10.), ("forced", 0, 20.)] {
            let children = page.snapshot.dom.children(page.node(id));
            let text = *children.last().unwrap();
            let rect = page.engine.range_rects((text, start), (text, start + 1))[0];
            assert_eq!(rect.y - page.rect(id)[1], 20., "{id}");
            assert_eq!(rect.width, advance, "{id}");
        }
    });
}

#[test]
fn upright_vertical_forms_are_selected_before_trimming_without_mutating_sideways_runs() {
    on_page(|| {
        let laid = common::lay_out_with(
            r#"<style>
                div { font:20px/1 sans-serif; writing-mode:vertical-rl; height:100px }
                #feature { text-spacing-trim:space-all; font-feature-settings:'vhal' }
                #sideways { text-orientation:sideways; font-feature-settings:'halt' }
               </style>
               <div id="pair">」「漢</div>
               <div id="feature">」「漢</div>
               <div id="sideways">」「漢</div>
               <div id="synthetic">」（漢</div>"#,
            "",
            std::sync::Arc::new(FullwidthCjkMeasurer),
        );
        for (id, expected_gid, offset) in [
            ("pair", 0xE002, 15.),
            ("feature", 0xE002, 15.),
            ("sideways", 0xE001, 10.),
            ("synthetic", u32::from('（'), 10.),
        ] {
            let text = laid.snapshot.dom.children(laid.node(id))[0];
            let mut glyphs = Vec::new();
            for item in laid.engine.display_list().items.iter() {
                if let PaintItem::Glyphs {
                    node,
                    glyphs: run,
                    origin,
                    ..
                } = item
                    && *node == text
                {
                    glyphs.extend(run.iter().map(|glyph| (glyph.id, origin[1] + glyph.x)));
                }
            }
            assert_eq!(glyphs.len(), 3, "{id}");
            assert_eq!(glyphs[1].0, expected_gid, "{id}");
            assert_eq!(glyphs[1].1 - glyphs[0].1, offset, "{id}");
            assert_eq!(glyphs[2].1 - glyphs[0].1, 30., "{id}");
            let rect = laid.engine.range_rects((text, 1), (text, 2))[0];
            assert_eq!(rect.height, 10., "{id}");
        }
    });
}

#[test]
fn trim_all_compresses_fullwidth_punctuation_across_spans_on_both_axes() {
    on_page(|| {
        let laid = common::lay_out_with(
            r#"<style>
                html, body { margin: 0 }
                .sample { font: 20px/1 sans-serif; white-space: pre }
                .vertical { writing-mode: vertical-rl; height: 160px }
                .all { text-spacing-trim: trim-all }
                .normal { text-spacing-trim: normal }
               </style>
               <div class="sample all" id="horizontal"><span>「</span>漢<span>・</span>漢<span>：</span><span>　</span><span>」</span></div>
               <div class="sample all vertical" id="vertical"><span>「</span>漢<span>・</span>漢<span>：</span><span>　</span><span>」</span></div>
               <div class="sample normal" id="horizontal-normal"><span>「</span>漢<span>・</span>漢<span>：</span><span>　</span><span>」</span></div>
               <div class="sample normal vertical" id="vertical-normal"><span>「</span>漢<span>・</span>漢<span>：</span><span>　</span><span>」</span></div>"#,
            "",
            std::sync::Arc::new(FullwidthCjkMeasurer),
        );
        let trimmed = [10., 20., 10., 20., 10., 20., 10.];
        let untrimmed = [20.; 7];
        for (id, vertical, expected) in [
            ("horizontal", false, trimmed),
            ("vertical", true, trimmed),
            ("horizontal-normal", false, untrimmed),
            ("vertical-normal", true, untrimmed),
        ] {
            let children = laid.snapshot.dom.children(laid.node(id));
            assert_eq!(children.len(), expected.len(), "{id}");
            for (child, want) in children.iter().copied().zip(expected) {
                let text = if laid
                    .snapshot
                    .dom
                    .get(child)
                    .is_some_and(|node| node.is_text())
                {
                    child
                } else {
                    laid.snapshot.dom.children(child)[0]
                };
                let rects = laid.engine.range_rects((text, 0), (text, 1));
                let rect = rects.first().expect("character rectangle");
                let advance = if vertical { rect.height } else { rect.width };
                assert!(
                    (advance - want).abs() < 0.5,
                    "{id}: {rect:?}, expected {want}"
                );
            }
        }
    });
}

#[test]
fn text_spacing_trim_modes_pairs_spans_and_line_edges() {
    on_page(|| {
        let html = format!(
            r#"{RESET}<style>
                body {{ font-size: 20px; line-height: 20px; }}
                .fit {{ display: inline-block; }}
                .box {{ width: 72px; }}
            </style>
            <div id="all-space" class="fit" style="text-spacing-trim: space-all">「漢。「『漢。）：「</div>
            <div id="norm-pairs" class="fit" style="text-spacing-trim: normal">「漢。「『漢。）：「</div>
            <div id="trim-start" class="fit" style="text-spacing-trim: trim-start">「漢。</div>
            <div id="trim-both" class="fit" style="text-spacing-trim: trim-both">「漢。</div>
            <div id="trim-all" class="fit" style="text-spacing-trim: trim-all">「漢「漢。」</div>
            <div id="shorthand-none" class="fit" style="text-spacing: none">漢。「漢</div>
            <div id="span-zero" class="fit" style="text-spacing-trim: normal">漢。<span>「漢</span></div>
            <div id="span-pad" class="fit" style="text-spacing-trim: normal">漢。<span style="padding-left: 4px">「漢</span></div>
            <div id="squeeze-normal" class="box" style="text-spacing-trim: normal">漢字漢。</div>
            <div id="squeeze-space-all" class="box" style="text-spacing-trim: space-all">漢字漢。</div>
            <div id="wrap-normal" style="width: 60px; text-spacing-trim: normal">漢字漢「漢</div>
            <div id="wrap-space-first" style="width: 60px; text-spacing-trim: space-first">漢字漢「漢</div>
            <div id="narrow-close" class="fit">漢）)漢</div>
            <div id="narrow-open" class="fit">漢(（漢</div>
            <div id="narrow-apart" class="fit">漢）(漢)（漢</div>
            <div id="br-normal" style="width: 200px; text-spacing-trim: normal">漢<br>「漢</div>
            <div id="br-trim-start" style="width: 200px; text-spacing-trim: trim-start">漢<br>「漢</div>
            <div id="co-pair" class="fit" style="text-spacing-trim: normal">」「</div>
            <div id="cm-colon" class="fit" style="text-spacing-trim: normal">）：</div>
            <div id="idsp-pairs" class="fit" style="text-spacing-trim: normal">）　「</div>
            <div id="vrl-pair" style="writing-mode: vertical-rl; text-spacing-trim: normal">」「</div>"#
        );
        let laid = common::lay_out_with(
            &html,
            "document.documentElement.id = 'page';",
            std::sync::Arc::new(FullwidthCjkMeasurer),
        );

        // Verify shrink-to-fit widths across all `text-spacing-trim` modes and span boundaries:
        // - `all-space`: 10 fullwidth chars @ 20px = 200px
        // - `norm-pairs`: `。「` + `「『` + `。）` + `）：` + `：「` => 5 trims (-50px) = 150px
        // - `trim-start`: trims leading `「` => 50px; `trim-both`: trims `「` and `。` => 40px
        // - `trim-all`: all 4 puncts trimmed => 80px; `text-spacing: none` => 80px
        // - `span-zero`: zero-width `<span>` does not block `。「` (70px); `span-pad`: barrier (84px)
        for (id, want) in [
            ("all-space", 200.),
            ("norm-pairs", 150.),
            ("trim-start", 50.),
            ("trim-both", 40.),
            ("trim-all", 80.),
            ("shorthand-none", 80.),
            ("span-zero", 70.),
            ("span-pad", 84.),
            // A narrow bracket is not trimmed, and trims the fullwidth one that turns to it.
            ("narrow-close", 60.),
            ("narrow-open", 60.),
            ("narrow-apart", 120.),
        ] {
            let got = laid.rect(id)[2];
            assert!(
                (got - want).abs() < 0.5,
                "{id}: expected w={want}, got {got}"
            );
        }

        // Line-end squeezing: `漢字漢。` (80px -> 70px) fits in 72px under `normal`, wraps under `space-all`.
        for (id, want_h) in [("squeeze-normal", 20.), ("squeeze-space-all", 40.)] {
            let got = laid.rect(id)[3];
            assert!(
                (got - want_h).abs() < 0.5,
                "{id}: expected h={want_h}, got {got}"
            );
        }

        // Verify glyph substitution + offset_delta on trimmed `「` in `#trim-start`.
        let ts_text = laid.snapshot.dom.children(laid.node("trim-start"))[0];
        let mut found_halt_glyph = false;
        for item in laid.engine.display_list().items.iter() {
            if let PaintItem::Glyphs { node, glyphs, .. } = item
                && *node == ts_text
            {
                let (g0, g1) = (glyphs.get(0).expect("g0"), glyphs.get(1).expect("g1"));
                assert_eq!(g0.id, 0xE001, "expected halt replacement glyph id");
                assert!(
                    (g0.x + 10.).abs() < 0.1 && (g1.x - 10.).abs() < 0.1,
                    "g0={g0:?} g1={g1:?}"
                );
                found_halt_glyph = true;
            }
        }
        assert!(
            found_halt_glyph,
            "missing trimmed glyph run for #trim-start"
        );

        // A line a soft wrap starts trims `「` under `space-first` and not under `normal`, as in
        // Chromium 142 (`ShouldTrimStartOfWrappedLine`); one after a `<br>` only under `trim-start`.
        let second_line_x = |id: &str| -> f32 {
            let children = laid.snapshot.dom.children(laid.node(id));
            let mut xs: Vec<(f32, f32)> = laid
                .engine
                .display_list()
                .items
                .iter()
                .filter_map(|item| match item {
                    PaintItem::Glyphs {
                        node,
                        origin,
                        glyphs,
                        ..
                    } if children.contains(node) => Some((origin[1], glyphs.get(0)?.x)),
                    _ => None,
                })
                .collect();
            xs.sort_by(|a, b| a.0.total_cmp(&b.0));
            xs.last().expect("second line").1
        };
        assert!(second_line_x("wrap-normal").abs() < 0.1);
        assert!((second_line_x("wrap-space-first") + 10.).abs() < 0.1);
        assert!(second_line_x("br-normal").abs() < 0.1);
        assert!((second_line_x("br-trim-start") + 10.).abs() < 0.1);

        // Close+Open trims the opening bracket (`FH`), Close+Colon trims Close (`HF`), and
        // ideographic space U+3000 participates in both Close+Space (`HF`) and Space+Open (`FH`).
        let co_text = laid.snapshot.dom.children(laid.node("co-pair"))[0];
        let co0 = laid.engine.range_rects((co_text, 0), (co_text, 1));
        let co1 = laid.engine.range_rects((co_text, 1), (co_text, 2));
        assert!(
            (co0[0].width - 20.).abs() < 0.5 && (co1[0].width - 10.).abs() < 0.5,
            "Close+Open must be FH (20, 10), got co0={co0:?}, co1={co1:?}"
        );
        let cm_text = laid.snapshot.dom.children(laid.node("cm-colon"))[0];
        let cm0 = laid.engine.range_rects((cm_text, 0), (cm_text, 1));
        let cm1 = laid.engine.range_rects((cm_text, 1), (cm_text, 2));
        assert!(
            (cm0[0].width - 10.).abs() < 0.5 && (cm1[0].width - 20.).abs() < 0.5,
            "Close+Colon must be HF (10, 20), got cm0={cm0:?}, cm1={cm1:?}"
        );
        assert!(
            (laid.rect("idsp-pairs")[2] - 40.).abs() < 0.5,
            "Close+U+3000+Open must trim both Close and Open to 40px, got {:?}",
            laid.rect("idsp-pairs")
        );
        // Vertical writing mode transposes `range_rects` so advances appear on rect height.
        let vrl_text = laid.snapshot.dom.children(laid.node("vrl-pair"))[0];
        let v0 = laid.engine.range_rects((vrl_text, 0), (vrl_text, 1));
        let v1 = laid.engine.range_rects((vrl_text, 1), (vrl_text, 2));
        assert!(
            (v0[0].height - 20.).abs() < 0.5
                && (v1[0].height - 10.).abs() < 0.5
                && (v1[0].y - (v0[0].y + 20.)).abs() < 0.5,
            "vertical-rl range_rects must expose trimmed vertical advances: v0={v0:?}, v1={v1:?}"
        );
    });
}

#[test]
fn a_font_asked_for_its_half_width_forms_gives_those_it_has() {
    on_page(|| {
        let html = format!(
            r#"{RESET}<style>
                body {{ font-size: 20px; line-height: 20px; }}
                .fit {{ display: inline-block; }}
            </style>
            <div id="halt" class="fit" style="font-feature-settings: 'halt'">漢「漢。</div>
            <div id="off" class="fit" style="font-feature-settings: 'halt' 0">漢「漢。</div>
            <div id="other-axis" class="fit" style="font-feature-settings: 'vhal'">漢「漢。</div>
            <div id="palt" class="fit" style="font-feature-settings: 'palt'">。「</div>
            <div id="proportional" class="fit"
                 style="font-variant-east-asian: proportional-width">。「</div>
            <div id="wrap" style="width: 60px; font-feature-settings: 'halt' 1">「漢「漢</div>"#
        );
        let laid = common::lay_out_with(&html, "", std::sync::Arc::new(FullwidthCjkMeasurer));
        // The mock font has such a form of `「` alone. The features that set the widths of the
        // glyphs leave no pair to trim.
        for (id, want) in [
            ("halt", 70.),
            ("off", 80.),
            ("other-axis", 80.),
            ("palt", 40.),
            ("proportional", 40.),
        ] {
            let got = laid.rect(id)[2];
            assert!((got - want).abs() < 0.5, "{id}: expected {want}, got {got}");
        }
        // Two brackets of 10 and two ideographs of 20 are one line of 60.
        assert_eq!(laid.rect("wrap")[3], 20.);
    });
}
