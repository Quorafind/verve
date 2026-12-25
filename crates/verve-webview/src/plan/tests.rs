//! Tests of the plan: what each kind of item is lowered to, and how frames, opacity groups
//! and masks are followed.

use super::*;
use verve_layout::{Border, Composite, Cursor, DecorationKind, FontKey, PlacedGlyph, Shadow};

const RED: Rgba = [1., 0., 0., 1.];
const BLUE: Rgba = [0., 0., 1., 1.];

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
