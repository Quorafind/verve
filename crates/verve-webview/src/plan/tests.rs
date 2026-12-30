//! Tests of the plan: what each kind of item is lowered to, and how frames, opacity groups
//! and masks are followed.

use super::*;
use verve_layout::{Border, Composite, Cursor, DecorationKind, FontKey, PlacedGlyph, Shadow};

const RED: Rgba = [1., 0., 0., 1.];
const BLUE: Rgba = [0., 0., 1., 1.];

#[test]
fn backdrop_keeps_clipped_transformed_groups_whole_and_in_order() {
    let fill = |bounds| Shape::Fill {
        bounds,
        radii: [0.; 4],
        paint: Paint::Solid(RED),
    };
    let commands = [
        plain_cmd(fill(Rect::new(0., 0., 5., 5.))),
        plain_cmd(Shape::OpacityBegin(0.5)),
        plain_cmd(Shape::TransformBegin([0., 1., -1., 0., 100., 0.])),
        Command {
            clip: Some(Rect::new(12., 21., 4., 8.)),
            shape: fill(Rect::new(10., 20., 20., 10.)),
        },
        plain_cmd(Shape::TransformEnd),
        plain_cmd(Shape::OpacityEnd),
        plain_cmd(fill(Rect::new(73., 13., 1., 1.))),
    ];
    // 旋转后 x 为 71..79，y 为 12..16，各边再留一个像素。
    assert_eq!(
        commands_bounds(&commands[1..6]),
        Some(Rect::new(70., 11., 10., 6.))
    );
    assert_eq!(
        commands_bounds(&commands),
        Some(Rect::new(0., 0., 80., 17.))
    );
    assert_eq!(
        backdrop_slice(&commands, Rect::new(72., 12., 3., 3.)),
        &commands[1..]
    );
    assert!(backdrop_slice(&commands, Rect::new(60., 10., 2., 2.)).is_empty());
    assert_eq!(commands_bounds(&[]), None);
}

#[test]
fn backdrop_reaches_blur_outside_the_original_filter_box() {
    let commands = [
        plain_cmd(Shape::FilterBegin {
            bounds: Rect::new(10., 20., 30., 10.),
            filters: vec![FilterOp::Blur(2.)],
        }),
        plain_cmd(Shape::FilterEnd),
    ];
    assert_eq!(
        commands_bounds(&commands),
        Some(Rect::new(4., 14., 42., 22.))
    );
    assert_eq!(
        backdrop_slice(&commands, Rect::new(5., 22., 1., 1.)),
        commands
    );
}

#[test]
fn viewport_hit_testing_includes_the_arc_but_excludes_right_and_bottom_edges() {
    let inside = |point| viewport_contains([40., 20.], [5., 0., 0., 0.], point);
    assert!(!inside([1., 1.]));
    assert!(inside([1., 2.]));
    assert!(inside([39., 1.]));
    assert!(!inside([40., 1.]));
    assert!(!inside([1., 20.]));
    assert!(!inside([f32::NAN, 0.]));
}

fn boxed(background: Vec<Fill>, border: Border, shadows: Vec<Shadow>) -> PaintItem {
    PaintItem::Box(Box::new(verve_layout::BoxItem::from_parts(
        1,
        Rect::new(10., 20., 100., 50.),
        [4.; 4],
        None,
        background,
        Vec::new(),
        border,
        shadows,
    )))
}

fn list(items: Vec<PaintItem>) -> DisplayList {
    DisplayList {
        revision: 1,
        items: items.into(),
        rasters: Default::default(),
        vectors: Default::default(),
        root: None,
        ..DisplayList::default()
    }
}

fn shapes(items: Vec<PaintItem>) -> Vec<Shape> {
    shapes_scrolled(items, [])
}

/// The shapes of `items`, with the frames of the list scrolled to `scrolls`.
fn shapes_scrolled<const N: usize>(
    items: Vec<PaintItem>,
    scrolls: [(NodeId, [f32; 2]); N],
) -> Vec<Shape> {
    let list = DisplayList {
        scrolls: scrolls.into_iter().collect(),
        ..list(items)
    };
    plan(&list, &|_| None)
        .commands
        .into_iter()
        .map(|cmd| cmd.shape)
        .collect()
}

fn words(node: NodeId, glyphs: &[f32]) -> PaintItem {
    PaintItem::Glyphs {
        node,
        origin: [10., 30.],
        font: FontKey(3),
        size: 10.,
        color: RED,
        glyphs: glyphs
            .iter()
            .enumerate()
            .map(|(byte, x)| PlacedGlyph {
                id: 7,
                x: *x,
                byte: byte as u32,
                is_emoji: false,
                font: FontKey(3),
            })
            .collect(),
        orientation: verve_layout::GlyphOrientation::Horizontal,
    }
}

#[test]
fn a_run_of_text_is_a_box_for_the_cursor_that_no_event_is_resolved_to() {
    let hitbox = PaintItem::Hitbox {
        node: 1,
        bounds: Rect::new(0., 0., 200., 50.),
        cursor: Cursor::Pointer,
        app_region: None,
    };
    // The element is node 1 and its words are the text node 2, which is not a hitbox.
    let made = plan(&list(vec![hitbox, words(2, &[0., 6.])]), &|_| None);
    assert_eq!(made.hitboxes.len(), 1);
    assert_eq!(made.hitboxes[0].node, 1);
    let [text] = &made.texts[..] else {
        panic!("{:?}", made.texts)
    };
    assert_eq!((text.node, text.after), (2, 1));
    // From the start of the words to a little past the last glyph, and a line high.
    assert_eq!((text.bounds.x, text.bounds.width), (10., 12.));
    assert!(text.bounds.contains(15., 30.) && !text.bounds.contains(40., 30.));
}

#[test]
fn a_hitbox_painted_after_a_run_covers_it_and_a_shadow_is_not_a_run() {
    let over = |node| PaintItem::Hitbox {
        node,
        bounds: Rect::new(0., 0., 200., 50.),
        cursor: Cursor::Auto,
        app_region: None,
    };
    // Node 1's words, then a box over them (node 3); the words twice is a text shadow.
    let made = plan(
        &list(vec![
            over(1),
            words(2, &[0., 6.]),
            words(2, &[0., 6.]),
            over(3),
        ]),
        &|_| None,
    );
    assert_eq!(made.texts.len(), 1, "the shadow is not a run of text");
    assert_eq!(made.hitboxes.len(), 2);
    assert!(made.text_at(15., 30., 0).is_some());
    assert!(made.text_at(15., 30., 1).is_none(), "covered by node 3");
    // Wrapped lines of one text node are two runs, not a shadow.
    let wrapped = plan(
        &list(vec![over(1), words(2, &[0., 6.]), words(2, &[0., 6., 12.])]),
        &|_| None,
    );
    assert_eq!(wrapped.texts.len(), 2);
}

#[test]
fn a_box_is_its_shadows_then_its_backgrounds_then_its_border() {
    let shadow = |inset| Shadow {
        offset: [1., 2.],
        blur: 3.,
        spread: 0.,
        color: [0., 0., 0., 0.5],
        inset,
    };
    let mut border = Border::NONE;
    border.widths = [1.; 4];
    border.colors = [RED; 4];
    border.styles = [BorderLine::Solid; 4];
    let drawn = shapes(vec![boxed(
        vec![Fill::Color(BLUE)],
        border,
        vec![shadow(true), shadow(false)],
    )]);
    let kinds: Vec<&str> = drawn
        .iter()
        .map(|shape| match shape {
            Shape::Shadow { inset: false, .. } => "drop",
            Shape::Shadow { inset: true, .. } => "inset",
            Shape::Fill { .. } | Shape::EllipticalFill { .. } => "fill",
            Shape::Border { .. } | Shape::StyledBorder { .. } | Shape::BorderImage { .. } => {
                "border"
            }
            Shape::Glyphs { .. } | Shape::Decoration { .. } => "text",
            Shape::Picture { .. } => "picture",
            Shape::Video { .. } => "video",
            Shape::Caret { .. } => "caret",
            Shape::MaskBegin(_) | Shape::MaskEnd => "mask",
            Shape::TransformBegin(_)
            | Shape::TransformEnd
            | Shape::BlendBegin(_)
            | Shape::BlendEnd
            | Shape::FilterBegin { .. }
            | Shape::FilterEnd
            | Shape::BackdropFilter { .. }
            | Shape::TextClipBegin(_)
            | Shape::TextClipEnd
            | Shape::RoundedClipBegin { .. }
            | Shape::RoundedClipEnd
            | Shape::OpacityBegin(_)
            | Shape::OpacityEnd => "effect",
        })
        .collect();
    assert_eq!(kinds, ["drop", "fill", "inset", "border"]);
}

fn masked_box(mask: verve_layout::MaskItem, node: NodeId) -> Vec<PaintItem> {
    vec![
        PaintItem::PushMask(Arc::new(mask)),
        boxed(vec![Fill::Color(BLUE)], Border::NONE, Vec::new()),
        PaintItem::PopMask,
        PaintItem::Hitbox {
            node,
            bounds: Rect::new(0., 0., 10., 10.),
            cursor: Cursor::Auto,
            app_region: None,
        },
    ]
}

#[test]
fn a_mask_group_is_a_pair_of_marks_around_the_shapes_with_its_layers_in_the_window() {
    let mask = verve_layout::MaskItem {
        bounds: Rect::new(5., 6., 30., 20.),
        scrolls: Vec::new(),
        layers: vec![
            verve_layout::MaskLayer {
                fills: vec![Fill::Color(RED)],
                composite: Composite::Subtract,
                luminance: true,
            },
            verve_layout::MaskLayer {
                fills: Vec::new(),
                composite: Composite::Add,
                luminance: false,
            },
        ],
        clip_shape: None,
    };
    let drawn = shapes(masked_box(mask, 1));
    let [Shape::MaskBegin(plan), Shape::Fill { .. }, Shape::MaskEnd] = &drawn[..] else {
        panic!("{drawn:?}");
    };
    assert_eq!(plan.bounds, Rect::new(5., 6., 30., 20.));
    assert_eq!(plan.layers.len(), 2);
    assert_eq!(plan.layers[0].composite, Composite::Subtract);
    assert!(plan.layers[0].luminance);
    assert!(
        matches!(&plan.layers[0].commands[..], [Command { clip: None, shape: Shape::Fill { bounds, .. } }]
            if *bounds == Rect::new(5., 6., 30., 20.))
    );
    assert!(plan.layers[1].commands.is_empty());
    // The pointer still reaches the box: a mask does not change what is hit.
    let made = plan_of(masked_box(
        verve_layout::MaskItem {
            bounds: Rect::new(0., 0., 10., 10.),
            scrolls: Vec::new(),
            layers: Vec::new(),
            clip_shape: None,
        },
        7,
    ));
    assert_eq!(made.hitboxes.len(), 1);
    assert_eq!(made.hitboxes[0].node, 7);
}

fn plan_of(items: Vec<PaintItem>) -> Plan {
    plan(&list(items), &|_| None)
}

#[test]
fn paint_plan_keeps_scrolled_effects_and_includes_inline_text_with_hits() {
    let hit = |node| PaintItem::Hitbox {
        node,
        bounds: Rect::new(0., 0., 200., 50.),
        cursor: Cursor::Pointer,
        app_region: None,
    };
    let mut items = vec![
        PaintItem::PushScroll { node: 9 },
        PaintItem::PushOpacity {
            node: 1,
            opacity: 0.5,
        },
        hit(1),
        boxed(vec![Fill::Color(RED)], Border::NONE, Vec::new()),
        words(2, &[0., 6.]),
        words(2, &[0., 6.]),
        hit(3),
        PaintItem::PopOpacity,
        PaintItem::PopScroll,
    ];
    items.extend(masked_box(
        verve_layout::MaskItem {
            bounds: Rect::new(0., 0., 100., 50.),
            scrolls: Vec::new(),
            layers: Vec::new(),
            clip_shape: None,
        },
        4,
    ));
    let list = list(items);
    let offset = |node| (node == 9).then_some([0., 5.]);
    let window = Rect::new(0., 0., 120., 80.);
    let full = plan_within(&list, &offset, window);
    assert_eq!(full.texts.len(), 1);
    assert_eq!(full.hitboxes.len(), 3);
    for include_hits in [false, true] {
        let paint = paint_plan_within(&list, &offset, window, include_hits);
        assert_eq!(paint.commands, full.commands);
        if include_hits {
            assert_eq!(paint.hitboxes, full.hitboxes);
            assert_eq!(paint.texts, full.texts);
        } else {
            assert_eq!(paint.hitboxes.capacity(), 0);
            assert_eq!(paint.texts.capacity(), 0);
        }
    }
}

#[test]
fn drawing_resolves_hits_in_order_without_storing_hitbox_placements() {
    use verve_layout::{AppRegionKind, TransformItem};
    let hit = |node, x, cursor, app_region| PaintItem::Hitbox {
        node,
        bounds: Rect::new(x, 5., 30., 20.),
        cursor,
        app_region,
    };
    let list = list(vec![
        PaintItem::PushClip {
            bounds: Rect::new(5., 0., 55., 20.),
            radii: [4.; 4],
        },
        PaintItem::PushScroll { node: 9 },
        hit(1, 10., Cursor::Pointer, Some(AppRegionKind::Drag)),
        hit(2, 90., Cursor::Text, None),
        PaintItem::PushTransform(Box::new(TransformItem {
            matrix: [1., 0., 0., 1., 3., 4.],
            scrolls: vec![9],
            sticky: None,
        })),
        hit(3, 20., Cursor::Text, Some(AppRegionKind::NoDrag)),
        PaintItem::PopTransform,
        PaintItem::PopScroll,
        PaintItem::PopClip,
        hit(4, 1., Cursor::Default, None),
    ]);
    let window = Rect::new(0., 0., 120., 80.);
    for x in [0., 15., 60.] {
        let offset = |node| (node == 9).then_some([x, 3.]);
        let full = plan_within(&list, &offset, window);
        let draw = paint_plan_within(&list, &offset, window, true);
        assert_eq!(draw, full);
        if x == 15. {
            assert_eq!(draw.hitboxes.len(), 3);
            assert_eq!(draw.hitboxes[0].bounds, Rect::new(5., 2., 20., 18.));
            assert_eq!(draw.hitboxes[1].node, 3);
            assert_eq!(draw.hitboxes[1].cursor, Cursor::Text);
            assert_eq!(draw.hitboxes[1].app_region, Some(AppRegionKind::NoDrag));
            assert_eq!(draw.hitboxes[2].bounds, Rect::new(1., 5., 30., 20.));
        }
        for include_hits in [true, false] {
            let (items, _, hits) = list.placed_for_draw(&offset, window, include_hits);
            assert_eq!(items.capacity(), 0);
            if include_hits {
                assert_eq!(hits, full.hitboxes);
            } else {
                assert_eq!(hits.capacity(), 0);
            }
        }
    }
}

#[test]
fn paint_plan_does_not_reserve_commands_for_hitboxes() {
    let list = list(
        (1..=256)
            .map(|node| PaintItem::Hitbox {
                node,
                bounds: Rect::new(0., 0., 20., 10.),
                cursor: Cursor::Pointer,
                app_region: None,
            })
            .collect(),
    );
    let window = Rect::new(0., 0., 120., 80.);
    let hits = paint_plan_within(&list, &|_| None, window, true);
    assert_eq!(hits, plan_within(&list, &|_| None, window));
    assert_eq!(hits.hitboxes.len(), 256);
    assert_eq!(hits.commands.capacity(), 0);
    assert_eq!(
        paint_plan_within(&list, &|_| None, window, false),
        Plan::default()
    );
}

#[test]
fn transparent_blended_cards_skip_paint_not_hit_testing() {
    let bounds = Rect::new(20., 30., 450., 570.);
    let card = |opacity| {
        plan_of(vec![
            PaintItem::PushOpacity { node: 1, opacity },
            PaintItem::PushBlendMode(BlendMode::Screen),
            PaintItem::Hitbox {
                node: 1,
                bounds,
                cursor: Cursor::Pointer,
                app_region: None,
            },
            PaintItem::Box(Box::new(verve_layout::BoxItem::from_parts(
                1,
                bounds,
                [12.; 4],
                None,
                vec![Fill::Color(RED), Fill::Color(BLUE)],
                vec![BlendMode::Normal, BlendMode::Screen],
                Border::NONE,
                Vec::new(),
            ))),
            PaintItem::PopBlendMode,
            PaintItem::PopOpacity,
        ])
    };
    let hidden = card(0.);
    assert!(hidden.commands.is_empty());
    assert_eq!(hidden.hitboxes.len(), 1);
    assert_eq!(hidden.hitboxes[0].node, 1);
    let visible = card(0.25);
    assert_eq!(visible.hitboxes, hidden.hitboxes);
    assert!(
        visible
            .commands
            .iter()
            .any(|command| matches!(command.shape, Shape::OpacityBegin(0.25)))
    );
    assert_eq!(
        visible
            .commands
            .iter()
            .filter(|command| matches!(command.shape, Shape::BlendBegin(BlendMode::Screen)))
            .count(),
        2
    );
}

#[test]
fn a_frame_moves_what_is_in_it_and_opacity_fades_it() {
    let items = vec![
        PaintItem::PushScroll { node: 9 },
        PaintItem::PushOpacity {
            node: 1,
            opacity: 0.5,
        },
        boxed(vec![Fill::Color(RED)], Border::NONE, Vec::new()),
        PaintItem::PopOpacity,
        PaintItem::PopScroll,
        PaintItem::Scroller {
            node: 9,
            viewport: Rect::new(0., 0., 200., 100.),
            content: [200., 400.],
            back: [false; 2],
            scrollbar: true,
            scrollbar_style: None,
        },
    ];
    let drawn = shapes_scrolled(items, [(9, [0., 15.])]);
    assert_eq!(
        drawn[0],
        Shape::Fill {
            bounds: Rect::new(10., 5., 100., 50.),
            radii: [4.; 4],
            paint: Paint::Solid([1., 0., 0., 0.5]),
        }
    );
    // The thumb: a quarter of the track, a fifteenth of the way down the 300 it can scroll.
    let Shape::Fill { bounds, .. } = &drawn[1] else {
        panic!("a scrollbar, got {drawn:?}");
    };
    assert_eq!((bounds.height, bounds.y), (25., 15. / 300. * 75.));
    assert_eq!(drawn.len(), 2, "no horizontal bar: the content fits across");
}

#[test]
fn text_in_a_frame_moves_with_it_and_fades_with_its_group() {
    let glyph = |x| PlacedGlyph {
        id: 7,
        x,
        byte: 0,
        is_emoji: false,
        font: FontKey(3),
    };
    let items = vec![
        PaintItem::PushScroll { node: 9 },
        PaintItem::PushOpacity {
            node: 1,
            opacity: 0.5,
        },
        PaintItem::Glyphs {
            node: 1,
            origin: [10., 30.],
            font: FontKey(3),
            size: 10.,
            color: RED,
            glyphs: vec![glyph(0.), glyph(6.)].into(),
            orientation: verve_layout::GlyphOrientation::Horizontal,
        },
        PaintItem::Decoration {
            kind: DecorationKind::Underline,
            bounds: Rect::new(10., 32., 12., 1.),
            color: BLUE,
            style: DecorationStyle::Wavy,
        },
        PaintItem::PopOpacity,
        PaintItem::PopScroll,
        PaintItem::Scroller {
            node: 9,
            viewport: Rect::new(0., 0., 200., 100.),
            content: [200., 400.],
            back: [false; 2],
            scrollbar: false,
            scrollbar_style: None,
        },
    ];
    let drawn = shapes_scrolled(items, [(9, [0., 15.])]);
    let Shape::Glyphs {
        origin,
        color,
        glyphs,
        bounds,
        ..
    } = &drawn[0]
    else {
        panic!("glyphs first, got {drawn:?}");
    };
    assert_eq!((*origin, *color), ([10., 15.], [1., 0., 0., 0.5]));
    assert_eq!(glyphs.len(), 2);
    assert!(bounds.contains(10., 15.) && bounds.contains(21., 15.));
    assert_eq!(
        drawn[1],
        Shape::Decoration {
            bounds: Rect::new(10., 17., 12., 1.),
            color: [0., 0., 1., 0.5],
            style: DecorationStyle::Wavy,
            through: false,
        }
    );
}

#[test]
fn transparent_gradient_middle_stop_takes_each_segments_own_color() {
    let fill = Fill::Linear {
        angle: 180.,
        stops: vec![(RED, 0.), ([0.; 4], 0.5), (BLUE, 1.)],
    };
    let drawn = shapes(vec![boxed(vec![fill], Border::NONE, Vec::new())]);
    let [
        Shape::Fill { paint: left, .. },
        Shape::Fill { paint: right, .. },
    ] = &drawn[..]
    else {
        panic!("expected two gradient strips, got {drawn:?}");
    };
    let segment = |from, to| Paint::Linear {
        angle: 180.,
        from: (from, 0.),
        to: (to, 1.),
    };
    assert_eq!(*left, segment(RED, [1., 0., 0., 0.]));
    assert_eq!(*right, segment([0., 0., 1., 0.], BLUE));
}

#[test]
fn transparent_gradient_border_image_preserves_stop_positions_and_alpha() {
    let item = verve_layout::BorderImageItem {
        node: 1,
        bounds: Rect::new(0., 0., 40., 40.),
        widths: [4.; 4],
        fill: Fill::Linear {
            angle: 90.,
            stops: vec![([0.; 4], 0.25), ([1., 0., 0., 0.5], 0.75)],
        },
        slice: [4.; 4],
        fill_center: false,
        repeat: [verve_layout::BorderImageRepeat::Stretch; 2],
    };
    let drawn = shapes(vec![PaintItem::BorderImage(Box::new(item))]);
    let [Shape::BorderImage { paint, .. }] = &drawn[..] else {
        panic!("expected a border image, got {drawn:?}");
    };
    assert_eq!(
        *paint,
        Paint::Linear {
            angle: 90.,
            from: ([1., 0., 0., 0.], 0.25),
            to: ([1., 0., 0., 0.5], 0.75),
        }
    );
}

#[test]
fn more_than_two_stops_along_an_axis_are_strips_of_two() {
    let fill = Fill::Linear {
        angle: 90.,
        stops: vec![(RED, 0.), (BLUE, 0.5), (RED, 1.)],
    };
    let drawn = shapes(vec![boxed(vec![fill], Border::NONE, Vec::new())]);
    let bounds: Vec<Rect> = drawn
        .iter()
        .map(|shape| match shape {
            Shape::Fill { bounds, .. } => *bounds,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        bounds,
        [Rect::new(10., 20., 50., 50.), Rect::new(60., 20., 50., 50.)]
    );
}

#[test]
fn a_border_of_four_colors_is_styled_border() {
    let mut border = Border::NONE;
    border.widths = [2.; 4];
    border.colors = [RED, BLUE, RED, BLUE];
    border.styles = [BorderLine::Solid; 4];
    let drawn = shapes(vec![boxed(Vec::new(), border, Vec::new())]);
    assert_eq!(drawn.len(), 1);
    assert!(matches!(
        drawn[0],
        Shape::StyledBorder {
            widths: [2., 2., 2., 2.],
            colors: [c0, c1, c2, c3],
            styles,
            ..
        } if c0 == RED && c1 == BLUE && c2 == RED && c3 == BLUE && styles == [BorderLine::Solid; 4]
    ));
}

#[test]
fn custom_scrollbar_width_color_dark_and_webkit_lower_to_themed_shapes() {
    use verve_layout::{ScrollbarStyle, ScrollbarWidth};

    let make = |style: ScrollbarStyle| {
        shapes_scrolled(
            vec![PaintItem::Scroller {
                node: 9,
                viewport: Rect::new(0., 0., 200., 100.),
                content: [200., 400.],
                back: [false; 2],
                scrollbar: style.width != ScrollbarWidth::None,
                scrollbar_style: Some(Box::new(style)),
            }],
            [(9, [0., 0.])],
        )
    };

    // Thin + custom thumb & track colors -> track fill followed by 4px thin thumb fill.
    let thin = make(ScrollbarStyle {
        width: ScrollbarWidth::Thin,
        thumb: Some(RED),
        track: Some(BLUE),
        ..ScrollbarStyle::default()
    });
    assert_eq!(thin.len(), 2);
    assert!(matches!(
        thin[0],
        Shape::Fill {
            bounds,
            paint: Paint::Solid(c),
            ..
        } if bounds == Rect::new(196., 0., 4., 100.) && c == BLUE
    ));
    assert!(matches!(
        thin[1],
        Shape::Fill {
            bounds,
            paint: Paint::Solid(c),
            ..
        } if bounds == Rect::new(196., 0., 4., 25.) && c == RED
    ));

    // WebKit custom 12px width with custom radius.
    let webkit = make(ScrollbarStyle {
        custom_width: Some(12.),
        thumb: Some(RED),
        track: Some(BLUE),
        thumb_radius: Some(2.),
        ..ScrollbarStyle::default()
    });
    assert_eq!(webkit.len(), 2);
    assert!(matches!(
        webkit[0],
        Shape::Fill { bounds, .. } if bounds.width == 12. && bounds.x == 188.
    ));
    assert!(matches!(
        webkit[1],
        Shape::Fill { radii, .. } if radii == [2.; 4]
    ));

    // Dark scheme uses a bright translucent thumb when unauthored.
    let dark = make(ScrollbarStyle {
        dark: true,
        ..ScrollbarStyle::default()
    });
    assert_eq!(dark.len(), 1);
    assert!(matches!(
        dark[0],
        Shape::Fill {
            paint: Paint::Solid(c),
            ..
        } if c[0] > 0.6 && c[1] > 0.6 && c[2] > 0.6
    ));

    // `scrollbar-width: none` emits no shapes.
    assert!(
        make(ScrollbarStyle {
            width: ScrollbarWidth::None,
            ..ScrollbarStyle::default()
        })
        .is_empty()
    );
}

#[test]
fn a_classic_left_scrollbar_draws_in_the_gutter_outside_the_scrollport() {
    use verve_layout::ScrollbarStyle;

    let shapes = shapes_scrolled(
        vec![PaintItem::Scroller {
            node: 9,
            viewport: Rect::new(15., 0., 85., 100.),
            content: [85., 200.],
            back: [false; 2],
            scrollbar: true,
            scrollbar_style: Some(Box::new(ScrollbarStyle {
                gutters: [0., 0., 0., 15.],
                track: Some(BLUE),
                thumb: Some(RED),
                ..ScrollbarStyle::default()
            })),
        }],
        [(9, [0., 100.])],
    );
    assert!(matches!(
        shapes[0],
        Shape::Fill { bounds, paint: Paint::Solid(color), .. }
            if bounds == Rect::new(0., 0., 15., 100.) && color == BLUE
    ));
    assert!(matches!(
        shapes[1],
        Shape::Fill { bounds, paint: Paint::Solid(color), .. }
            if bounds == Rect::new(1., 50., 13., 50.) && color == RED
    ));
}

#[test]
fn classic_scrollbars_use_only_the_selected_start_gutters() {
    use verve_layout::ScrollbarStyle;

    let draw = |tracks_on_start, hidden_tracks| {
        shapes_scrolled(
            vec![PaintItem::Scroller {
                node: 9,
                viewport: Rect::new(15., 10., 180., 80.),
                content: [360., 160.],
                back: [false; 2],
                scrollbar: true,
                scrollbar_style: Some(Box::new(ScrollbarStyle {
                    gutters: [10., 15., 10., 15.],
                    tracks_on_start,
                    hidden_tracks,
                    track: Some(BLUE),
                    thumb: Some(RED),
                    ..ScrollbarStyle::default()
                })),
            }],
            [(9, [0., 0.])],
        )
    };
    let fills = |shapes: Vec<Shape>| {
        shapes
            .into_iter()
            .map(|shape| match shape {
                Shape::Fill {
                    bounds,
                    paint: Paint::Solid(color),
                    ..
                } => (bounds, color),
                other => panic!("unexpected scrollbar shape: {other:?}"),
            })
            .collect::<Vec<_>>()
    };

    let start = fills(draw([true, true], [false, false]));
    assert_eq!(start.len(), 4);
    assert_eq!(start[0], (Rect::new(0., 10., 15., 80.), BLUE));
    assert_eq!(start[2], (Rect::new(15., 0., 180., 10.), BLUE));
    assert!(start[1].0.x >= 0. && start[1].0.x + start[1].0.width <= 15.);
    assert!(start[3].0.y >= 0. && start[3].0.y + start[3].0.height <= 10.);

    let end = fills(draw([false, false], [false, false]));
    assert_eq!(end.len(), 4);
    assert_eq!(end[0], (Rect::new(195., 10., 15., 80.), BLUE));
    assert_eq!(end[2], (Rect::new(15., 90., 180., 10.), BLUE));

    let horizontal_hidden = fills(draw([true, true], [true, false]));
    assert_eq!(horizontal_hidden.len(), 2);
    assert_eq!(horizontal_hidden[0], (Rect::new(0., 10., 15., 80.), BLUE));
    let vertical_hidden = fills(draw([true, true], [false, true]));
    assert_eq!(vertical_hidden.len(), 2);
    assert_eq!(vertical_hidden[0], (Rect::new(15., 0., 180., 10.), BLUE));
}

#[test]
fn transparent_scrollbar_colors_do_not_fall_back_to_default_paint() {
    use verve_layout::ScrollbarStyle;

    let make = |style: ScrollbarStyle| {
        shapes_scrolled(
            vec![PaintItem::Scroller {
                node: 9,
                viewport: Rect::new(0., 0., 200., 100.),
                content: [200., 400.],
                back: [false; 2],
                scrollbar: true,
                scrollbar_style: Some(Box::new(style)),
            }],
            [(9, [0., 0.])],
        )
    };
    let transparent = [0., 0., 0., 0.];
    assert!(
        make(ScrollbarStyle {
            thumb: Some(transparent),
            track: Some(transparent),
            ..ScrollbarStyle::default()
        })
        .is_empty()
    );
    let thumb = make(ScrollbarStyle {
        thumb: Some(RED),
        track: Some(transparent),
        ..ScrollbarStyle::default()
    });
    assert_eq!(thumb.len(), 1);
    assert!(matches!(
        thumb[0],
        Shape::Fill { bounds, paint: Paint::Solid(c), .. }
            if bounds == Rect::new(194., 0., 6., 25.) && c == RED
    ));
}
