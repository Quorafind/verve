use super::*;
use crate::measure::{FontKey, HeadlessMeasurer};

#[test]
fn stops_follow_the_glyphs_and_add_spacing() {
    let text = "ab c";
    let run = HeadlessMeasurer.shape(text, FontKey(0), 10.);
    let (stops, shifts) = stops_of(&run, text, 1., 2.);
    let xs: Vec<f32> = stops.iter().map(|&(_, x)| x).collect();
    // Half an em is 5; letter spacing 1 after each character, 2 more after the space.
    assert_eq!(xs, vec![0., 6., 12., 20., 26.]);
    assert_eq!(&*shifts, &[0., 1., 2., 5., 6.]);
}

#[test]
fn the_stops_inside_a_cluster_are_spread_evenly() {
    // One glyph for three characters, 30 wide.
    let text = "abc";
    let run = ShapedRun {
        font: FontKey(0),
        size: 10.,
        glyphs: crate::measure::GlyphBuf::from_placed(&[crate::measure::PlacedGlyph {
            id: 1,
            x: 0.,
            byte: 0,
            is_emoji: false,
            font: FontKey(0),
        }]),
        width: 30.,
    };
    let (stops, shifts) = stops_of(&run, text, 0., 0.);
    assert!(shifts.is_empty());
    let xs: Vec<f32> = stops.iter().map(|&(_, x)| x).collect();
    assert_eq!(xs, vec![0., 10., 20., 30.]);
    // On-demand ordered-glyph caret interpolation matches `stops_of` identically.
    let on_demand: Vec<f32> = (0..=3)
        .map(|b| x_at_ordered_glyphs(text, &run, b))
        .collect();
    assert_eq!(on_demand, xs);
}

#[test]
fn on_demand_caret_handles_multi_glyph_cluster_and_utf8() {
    // First char '中' (bytes 0..3) has two glyphs at byte 0; second char '文' (bytes 3..6)
    // has no glyph; third char 'a' (byte 6) has a glyph at x=20.
    let text = "中文a";
    let run = ShapedRun {
        font: FontKey(0),
        size: 10.,
        glyphs: crate::measure::GlyphBuf::from_placed(&[
            PlacedGlyph {
                id: 1,
                x: 0.,
                byte: 0,
                is_emoji: false,
                font: FontKey(0),
            },
            PlacedGlyph {
                id: 2,
                x: 4.,
                byte: 0,
                is_emoji: false,
                font: FontKey(0),
            },
            PlacedGlyph {
                id: 3,
                x: 20.,
                byte: 6,
                is_emoji: false,
                font: FontKey(0),
            },
        ]),
        width: 25.,
    };
    let (stops, _) = stops_of(&run, text, 0., 0.);
    let expected: Vec<f32> = stops.iter().map(|&(_, x)| x).collect();
    let got: Vec<f32> = [0, 3, 6, 7]
        .into_iter()
        .map(|b| x_at_ordered_glyphs(text, &run, b))
        .collect();
    assert_eq!(got, expected);
    assert_eq!(got, vec![0., 10., 20., 25.]);
}

#[test]
fn ifc_core_types_stay_compact() {
    assert!(std::mem::size_of::<Item>() <= 8);
    assert!(std::mem::size_of::<super::chunks::Piece>() <= 16);
    assert!(std::mem::size_of::<Span>() <= 40);
    assert!(
        std::mem::size_of::<Ifc>() <= 144,
        "Ifc grew to {} bytes",
        std::mem::size_of::<Ifc>()
    );
    assert!(
        std::mem::size_of::<TextStyle>() <= 128,
        "TextStyle grew to {} bytes",
        std::mem::size_of::<TextStyle>()
    );
}

pub(in crate::inline) fn text_parts(content: &str, align: TextAlign, ws: WhiteSpace) -> Parts {
    use crate::inline::space::{ByteMap, Transform};
    use crate::inline::style::{LineHeight, VerticalAlign};
    use crate::measure::FontMetrics;

    let root = Arc::new(TextStyle {
        size: 14.,
        font: FontKey(0),
        metrics: FontMetrics {
            ascent: 11.,
            descent: 3.,
            line_gap: 0.,
            x_height: 7.,
            cap_height: 10.,
        },
        line_height: LineHeight::Normal,
        white_space: ws,
        word_break: WordBreak::Normal,
        line_break: crate::inline::breaks::LineBreak::Auto,
        overflow_wrap: OverflowWrap::Normal,
        hyphens: Hyphens::Manual,
        align,
        align_last: TextAlignLast::Auto,
        text_wrap_style: TextWrapStyle::Auto,
        text_spacing_trim: crate::inline::style::TextSpacingTrim::Normal,
        punctuation: Default::default(),
        orientation: crate::inline::style::TextOrientation::Mixed,
        indent: Dim::Px(0.),
        indent_hanging: false,
        indent_each_line: false,
        transform: Transform::None,
        letter_spacing: 0.,
        word_spacing: 0.,
        vertical_align: VerticalAlign::Baseline,
        color: [0., 0., 0., 1.],
        rtl: false,
        tab_size: 8,
        ellipsis: false,
        line_clamp: None,
        default_paint: Arc::new(TextPaint {
            color: [0., 0., 0., 1.],
            decorations: Vec::new(),
            shadows: Vec::new(),
        }),
        select_none: false,
    });
    let run = HeadlessMeasurer.shape(content, FontKey(0), 14.);
    let text_item = TextItem::new(
        10,
        false,
        None,
        None,
        Arc::clone(&root),
        Arc::clone(&root.default_paint),
        Processed {
            text: content.into(),
            map: ByteMap::Shift(0),
        },
        run,
        content.len() as u32,
    );
    Parts {
        node: 1,
        root,
        items: vec![Item::Text(0)],
        texts: vec![text_item],
        spans: Vec::new(),
        atoms: Vec::new(),
        clips: false,
        webkit_box: false,
        first_line: None,
    }
}

#[test]
fn page_reuses_wrapped_lines_without_caching_intermediate_widths() {
    let make = || {
        Ifc::new(text_parts(
            "one two three four five six seven eight nine ten",
            TextAlign::Justify,
            WhiteSpace::Normal,
        ))
    };
    let mut ifc = make();
    let mut width = 88.;
    let mut current = ifc.layout(width, &HeadlessMeasurer);
    for next in [119.25, 65., 88.] {
        let space = Size {
            width: AvailableSpace::Definite(next),
            height: AvailableSpace::MaxContent,
        };
        let probe = ifc.measure_page_leaf_with_floats(
            Size::NONE,
            space,
            RoomFit::Fill,
            &[],
            false,
            &HeadlessMeasurer,
        );
        assert!(ifc.matches_cached_layout(width, &current));
        let isolated = ifc.measure_leaf_with_floats(
            Size::NONE,
            space,
            RoomFit::Fill,
            &[],
            true,
            &HeadlessMeasurer,
        );
        assert!(ifc.matches_cached_layout(width, &current));
        let page = ifc.measure_page_leaf_with_floats(
            Size::NONE,
            space,
            RoomFit::Fill,
            &[],
            true,
            &HeadlessMeasurer,
        );
        let expected = make().layout(next, &HeadlessMeasurer);
        assert!(expected.lines.len() > 1);
        assert_eq!(page.size, probe.size);
        assert_eq!(page.size, isolated.size);
        assert_eq!(page.first_baselines.y, Some(expected.first_baseline));
        assert_eq!(page.last_baselines.y, Some(expected.last_baseline));
        let (key, cached) = ifc.laid.clone().expect("页面应保留完整行盒");
        assert_eq!(key, next.to_bits());
        assert_eq!(*cached, *expected);
        current = ifc.layout(next, &HeadlessMeasurer);
        assert!(Arc::ptr_eq(&cached, &current));
        ifc.compact_after_layout();
        width = next;
    }
}

#[test]
fn reuse_parts_keeps_lines_and_rejects_changed_text_inputs() {
    let make = || text_parts("Hello!", TextAlign::Start, WhiteSpace::Normal);
    let props = BoxProps::anonymous();
    let mut ifc = Ifc::of_box(make(), 2, &props);
    let lines = ifc.layout(80., &HeadlessMeasurer);
    let mut parts = make();
    assert!(!Arc::ptr_eq(&ifc.root, &parts.root));
    assert!(ifc.reuse_parts(&parts, 5, &props));
    assert_eq!(ifc.box_index, 5);
    assert!(ifc.matches_cached_layout(80., &lines));
    parts.texts[0].generated = true;
    assert!(!ifc.reuse_parts(&parts, 6, &props));
    parts.texts[0].generated = false;
    parts.texts[0].processed.map = crate::inline::space::ByteMap::Shift(1);
    assert!(!ifc.reuse_parts(&parts, 6, &props));
    let mut parts = make();
    parts.texts[0].style = Arc::new((*parts.root).clone());
    assert!(!ifc.reuse_parts(&parts, 6, &props));
    parts.texts[0].style = Arc::clone(&parts.root);
    Arc::make_mut(&mut parts.texts[0].paint).color[3] = 0.25;
    assert!(!ifc.reuse_parts(&parts, 6, &props));
    assert_eq!(ifc.box_index, 5);
    assert!(ifc.matches_cached_layout(80., &lines));
}

#[test]
fn reuse_parts_checks_spans_first_line_and_control_metrics() {
    let make = || {
        let mut parts = text_parts("Title", TextAlign::Start, WhiteSpace::Normal);
        parts.first_line = Some(Arc::clone(&parts.root));
        parts.spans.push(Span {
            node: 3,
            parent: None,
            style: Arc::clone(&parts.root),
            edges: None,
            paint: None,
        });
        parts.items = vec![Item::Open(0), Item::Text(0), Item::Close(0)];
        parts.texts[0].span = Some(0);
        parts
    };
    let mut props = BoxProps::anonymous();
    props.intrinsic = [Some(80.), None];
    let mut ifc = Ifc::of_box(make(), 1, &props);
    let mut parts = make();
    assert!(ifc.reuse_parts(&parts, 2, &props));
    parts.spans[0].node = 4;
    assert!(!ifc.reuse_parts(&parts, 3, &props));
    parts.spans[0].node = 3;
    parts.first_line = None;
    assert!(!ifc.reuse_parts(&parts, 3, &props));
    let parts = make();
    props.fits_text = !props.fits_text;
    assert!(!ifc.reuse_parts(&parts, 3, &props));
    props.fits_text = !props.fits_text;
    props.writing_mode = WritingMode::VerticalRl;
    assert!(!ifc.reuse_parts(&parts, 3, &props));
    assert_eq!(ifc.box_index, 2);
}

#[test]
fn simple_single_text_fast_path_matches_general_layout() {
    use crate::inline::lines;

    let measurer = HeadlessMeasurer;
    let modes = [
        WritingMode::HorizontalTb,
        WritingMode::VerticalRl,
        WritingMode::VerticalLr,
        WritingMode::SidewaysRl,
        WritingMode::TurnedLr,
        WritingMode::SidewaysLr,
    ];
    let cases = [
        ("Item 42", TextAlign::Start, WhiteSpace::Normal),
        ("kind 3", TextAlign::Center, WhiteSpace::Normal),
        ("546 KB", TextAlign::Right, WhiteSpace::Normal),
        ("SingleWord", TextAlign::End, WhiteSpace::Nowrap),
    ];
    for (mode, (content, align, ws)) in modes
        .into_iter()
        .flat_map(|mode| cases.map(|case| (mode, case)))
    {
        let mut fast = Ifc::new(text_parts(content, align, ws));
        let mut general = Ifc::new(text_parts(content, align, ws));
        fast.mode = mode;
        general.mode = mode;
        general.ensure_chunks();
        if mode == WritingMode::HorizontalTb && content == "Item 42" {
            check_wrapped_metrics(&mut general, &measurer);
            general.ensure_chunks();
        }
        assert_eq!(
            fast.max_content(&measurer),
            lines::build(&general, &measurer, f32::INFINITY, false).width
        );
        assert_eq!(
            fast.min_content(&measurer),
            lines::min_content(&general, &measurer)
        );
        for width in [320., f32::INFINITY] {
            let expected = lines::build(&general, &measurer, width, true);
            let got_size = fast.size(width, &measurer);
            assert_eq!(got_size, [expected.width, expected.height]);
            let got_layout = fast.layout(width, &measurer);
            assert_eq!(*got_layout, expected);
            assert!(
                fast.chunks.is_none(),
                "fast path must never build ChunkPool"
            );
        }
    }
}

fn check_wrapped_metrics(ifc: &mut Ifc, measurer: &HeadlessMeasurer) {
    let expected = crate::inline::lines::build(ifc, measurer, 30., true);
    assert!(expected.lines.len() > 1);
    let metrics = ifc.horizontal_metrics(30., &[], LeafPass::Independent, measurer);
    assert_eq!(
        metrics,
        (
            expected.height,
            Some(expected.first_baseline),
            Some(expected.last_baseline)
        )
    );
    let (_, lines) = ifc.laid.clone().expect("saved line geometry");
    assert_eq!(*lines, expected);
    ifc.compact_after_layout();
    assert_eq!(ifc.size(30., measurer), [expected.width, expected.height]);
    assert!(ifc.chunks.is_none());
    assert!(Arc::ptr_eq(&lines, &ifc.layout(30., measurer)));
    assert!(!Arc::ptr_eq(&lines, &ifc.layout(35., measurer)));
}
