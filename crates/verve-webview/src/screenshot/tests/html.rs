use super::*;

#[test]
#[cfg(feature = "gpui")]
fn graph_card_keeps_one_bake_while_rows_cross_the_viewport() {
    use crate::pictures::Pictures;
    use crate::plan::{Shape, plan_within};

    let html = r#"<style>
        body { margin:0; padding-top:192px; height:1500px }
        section { margin-left:12px; width:144px; height:168px; overflow:hidden; border-radius:12px }
        article { margin:12px; background:#181818; box-shadow:0 3px 6px #0008 }
        article div { height:24px; background:#700 }
        article div:last-child { background:#0f0 }
        </style>
        <section><article><div></div><div></div><div></div>
        <div></div><div></div><div></div></article></section>"#;
    let (list, _) = layout_and_render_html(html, (180, 192), None, None);
    let root = list.root.expect("scrollable page");
    let viewport = Rect::new(0., 0., 180., 192.);
    let mut pictures = Pictures::default();
    let mut first = None;
    let mut full_count = 0;
    for offset in [192., 64., 106.25, 152., 192., 245., 292.75, 320., 213., 96.] {
        let position = |node| (node == root).then_some([0., offset]);
        let projected = plan_within(&list, &position, viewport);
        let commands = &projected.commands;
        let start = commands
            .iter()
            .position(|cmd| matches!(cmd.shape, Shape::RoundedClipBegin { .. }))
            .expect("rounded card");
        let Shape::RoundedClipBegin { bounds, radii } = commands[start].shape else {
            unreachable!()
        };
        let group = &commands[start + 1..];
        let end = group
            .iter()
            .position(|cmd| matches!(cmd.shape, Shape::RoundedClipEnd))
            .expect("clip end");
        let group = &group[..end];
        assert!(
            group
                .iter()
                .any(|cmd| matches!(cmd.shape, Shape::Shadow { .. }))
        );
        let baked = pictures
            .rounded_clipped(&list, (bounds, radii, group), viewport, 1., None)
            .expect("card pixels");
        assert_eq!(baked.y, 192 - offset.round() as i32);
        if let Some(previous) = &first {
            assert!(Arc::ptr_eq(previous, &baked.image), "rebaked at {offset}");
        } else {
            first = Some(Arc::clone(&baked.image));
            full_count = group.len();
        }
        let data = baked.image.as_bytes(0).unwrap();
        let index = (144 * 144 + 72) * 4;
        assert_eq!(&data[index..index + 4], &[0, 255, 0, 255], "last row");
        assert_eq!(data[3], 0, "rounded corner");
        pictures.end_frame();
    }
    let partial = |node| (node == root).then_some([0., 64.]);
    let exact_count = list.placed_within(&partial, viewport).len();
    assert_eq!(
        list.placed_masked(&partial, Some(viewport)).0.len(),
        exact_count
    );
    assert!(list.placed_for_paint(&partial, viewport).0.len() > exact_count);

    let position = |node| (node == root).then_some([0., 192.]);
    let short = Rect::new(0., 0., 180., 48.);
    let visible = plan_within(&list, &position, short);
    let fills = visible
        .commands
        .iter()
        .filter(|cmd| matches!(cmd.shape, Shape::Fill { .. }))
        .count();
    assert!(
        fills < full_count - 1,
        "oversized card must still cull rows"
    );
}

#[test]
fn deferred_svg_repaint_never_flashes_the_unscrolled_page() {
    const STACK: usize = 32 << 20;
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(|| {
            verve::set_thread_stack(STACK);
            let mut runtime = verve::Runtime::new();
            let document = verve_dom::install(
                &mut runtime,
                verve_dom::Options {
                    viewport: (120., 80.),
                    ..Default::default()
                },
            )
            .expect("document");
            runtime
                .eval(
                    r#"document.body.style.cssText = 'margin:0;background:#0f0f0f';
                    document.body.innerHTML = `<div style="height:200px;background:white"></div>
                      <svg style="display:block" width="40" height="80">
                        <linearGradient id="light"><stop stop-color="red"/>
                          <stop offset="1" stop-color="blue"/></linearGradient>
                        <rect width="40" height="80" fill="url(#light)"/>
                      </svg><div style="height:300px"></div>`;"#,
                )
                .expect("page");
            let mut layout =
                verve_page::PageLayout::install(&document, Arc::new(verve_layout::HeadlessMeasurer));
            document.ensure_layout();
            let (first, _) = layout.list();
            let root = first.root.expect("scrollable page");
            let draw = |list: &DisplayList| {
                render(list, (120, 80), Some([1.; 4]), &|_| None).expect("frame")
            };
            assert_eq!(pixel(&draw(&first), 60, 20), [255; 4]);
            let mut previous = None;
            for (offset, shift) in [(200, 0.1), (208, 0.2), (216, 0.3), (204, 0.1)] {
                runtime
                    .eval(&format!(
                        "scrollTo(0, {offset}); document.querySelector('svg').getBoundingClientRect();"
                    ))
                    .expect("scroll");
                let (scrolled, _) = layout.list();
                assert_eq!(scrolled.scrolls[&root][1], offset as f32);
                runtime
                    .eval(&format!(
                        "document.getElementById('light').setAttribute('gradientTransform', \
                         'translate({shift},0)'); window.scrollY;"
                    ))
                    .expect("scroll listener");
                document.ensure_layout();
                let (published, changed) = layout.list();
                assert!(changed);
                let picture = draw(&published);
                assert_eq!(pixel(&picture, 60, 20), [15, 15, 15, 255], "offset {offset}");
                assert_eq!(published.scrolls, scrolled.scrolls);
                let gradient = pixel(&picture, 20, 20);
                assert!(gradient[0] > 0 && gradient[1] == 0 && gradient[2] > 0);
                assert_ne!(previous.replace(gradient), Some(gradient));
            }
        })
        .expect("spawn")
        .join()
        .expect("join");
}

#[test]
fn scrollbar_color_width_and_webkit_pseudo_render_themed_pixels() {
    let html = r#"<style>
        body { margin: 0; }
        #std { overflow-y: scroll; width: 60px; height: 60px; scrollbar-width: thin; scrollbar-color: #ff0000 #00ff00; }
        #wk { overflow-y: scroll; width: 60px; height: 60px; }
        #wk::-webkit-scrollbar { width: 12px; }
        #wk::-webkit-scrollbar-track { background-color: #0000ff; }
        #wk::-webkit-scrollbar-thumb { background-color: #ffff00; }
        .tall { height: 240px; }
    </style>
    <div id="std"><div class="tall"></div></div>
    <div id="wk"><div class="tall"></div></div>"#;
    let (_, pic) = layout_and_render_html(html, (60, 120), None, Some([1.; 4]));
    // The standard thin scrollbar occupies the rightmost 8px; its track shows below the thumb.
    assert_eq!(pixel(&pic, 58, 10), [255, 0, 0, 255]);
    assert_eq!(pixel(&pic, 58, 45), [0, 255, 0, 255]);
    // WebKit 12px scrollbar (x=48..60, y=60..120): yellow thumb at top (y=70), blue track below (y=105).
    assert_eq!(pixel(&pic, 54, 70), [255, 255, 0, 255]);
    assert_eq!(pixel(&pic, 54, 105), [0, 0, 255, 255]);
}

#[test]
fn dark_color_scheme_renders_dark_controls_and_selection_reads_author_colors() {
    let html = r#"<style>
        body { margin: 0; color-scheme: dark; background: #121212; }
        input[type=text] { display: block; width: 100px; height: 24px; }
        input[type=checkbox] { display: block; }
        p { margin: 0; font-size: 16px; color: #ffffff; }
        p::selection { background-color: rgb(255, 0, 128); color: rgb(255, 255, 0); }
    </style>
    <input id="t" type="text" value="abc">
    <input id="c" type="checkbox">
    <p id="p">Hello</p>"#;
    let (list, pic) = layout_and_render_html_with(
        html,
        (120, 120),
        None,
        Some([0.07, 0.07, 0.07, 1.]),
        |snapshot, engine| {
            let p = snapshot
                .dom
                .element_by_id(snapshot.dom.document, "p")
                .expect("paragraph element");
            let text = snapshot.dom.children(p)[0];
            engine.set_selection(Some(((text, 0), (text, 5))));
        },
    );
    // Text field interior uses dark field background (#3b3b3b = 59), not light white (255).
    let field_px = pixel(&pic, 50, 12);
    assert!(
        field_px[0] < 90 && field_px[1] < 90 && field_px[2] < 90,
        "field={field_px:?}"
    );
    // Checkbox ControlLook carries dark: true.
    let has_dark_cb = list.items.iter().any(|item| {
        matches!(
            item,
            PaintItem::Control(ctrl)
                if matches!(ctrl.kind, verve_layout::ControlKind::Checkbox { .. }) && ctrl.look.dark
        )
    });
    assert!(has_dark_cb, "expected Checkbox ControlLook with dark=true");
    // Author ::selection background (255, 0, 128) and text color (255, 255, 0) applied.
    let has_sel_bg = list.items.iter().any(|item| {
        matches!(
            item,
            PaintItem::Box(b)
                if (b.background_color[0] - 1.).abs() < 0.02
                    && b.background_color[1] < 0.02
                    && (b.background_color[2] - 128. / 255.).abs() < 0.02
        )
    });
    assert!(has_sel_bg, "expected authored ::selection background-color");
    let has_sel_fg = list.items.iter().any(|item| {
        matches!(
            item,
            PaintItem::Glyphs { color, .. }
                if (color[0] - 1.).abs() < 0.02
                    && (color[1] - 1.).abs() < 0.02
                    && color[2] < 0.02
        )
    });
    assert!(has_sel_fg, "expected authored ::selection text color");
}

#[test]
fn sticky_tr_alone_also_sticks_while_scrolling() {
    let html = r#"<style>
        body { margin: 0; }
        #scroller { overflow-y: auto; height: 80px; width: 100px; }
        table { border-collapse: collapse; width: 100px; }
        tr.pin { position: sticky; top: 0; background: #ff00ff; }
        td { height: 25px; padding: 0; }
        tr.plain td { background: #00ffff; }
    </style>
    <div id="scroller">
        <table>
            <tbody>
                <tr class="pin"><td>StickyRow</td></tr>
                <tr class="plain"><td>B1</td></tr>
                <tr class="plain"><td>B2</td></tr>
                <tr class="plain"><td>B3</td></tr>
                <tr class="plain"><td>B4</td></tr>
                <tr class="plain"><td>B5</td></tr>
            </tbody>
        </table>
    </div>"#;
    let script = "document.getElementById('scroller').scrollTop = 50;";
    let (_, pic) = layout_and_render_html(html, (100, 80), Some(script), Some([1.; 4]));
    assert_eq!(pixel(&pic, 50, 10), [255, 0, 255, 255]);
    assert_eq!(pixel(&pic, 50, 50), [0, 255, 255, 255]);
}

#[test]
fn sticky_thead_rows_and_sticky_tr_stick_rigidly_while_scrolling() {
    let html = r#"<style>
        body { margin: 0; }
        #scroller { overflow-y: auto; height: 80px; width: 100px; }
        table { border-collapse: collapse; width: 100px; }
        thead { position: sticky; top: 0; }
        thead tr:first-child th { height: 20px; padding: 0; background: #ff0000; }
        thead tr:nth-child(2) th { height: 20px; padding: 0; background: #00ff00; }
        tbody td { height: 40px; padding: 0; background: #0000ff; }
    </style>
    <div id="scroller">
        <table>
            <thead>
                <tr><th>H1</th></tr>
                <tr><th>H2</th></tr>
            </thead>
            <tbody>
                <tr><td>B1</td></tr>
                <tr><td>B2</td></tr>
                <tr><td>B3</td></tr>
                <tr><td>B4</td></tr>
            </tbody>
        </table>
    </div>"#;
    let script = "document.getElementById('scroller').scrollTop = 60;";
    let (_, pic) = layout_and_render_html(html, (100, 80), Some(script), Some([1.; 4]));
    // After scrolling 60px down, row 0 (red) sticks at y=0..20, row 1 (green) sticks at y=20..40,
    // and tbody (blue) shows below at y=60.
    assert_eq!(pixel(&pic, 50, 10), [255, 0, 0, 255]);
    assert_eq!(pixel(&pic, 50, 30), [0, 255, 0, 255]);
    assert_eq!(pixel(&pic, 50, 60), [0, 0, 255, 255]);
}

#[test]
#[cfg(feature = "svg-filters")]
fn svg_url_clip_path_mask_filter_and_light_dark_image_render_correctly() {
    let html = r##"<style>
        body { margin: 0; background: #ffffff; }
        .row { display: flex; }
        .box { width: 40px; height: 40px; }
        #clip { background: #ff0000; clip-path: url(#c); }
        #mask { background: #0000ff; mask-image: url(#m); }
        #filt { background: #ff0000; filter: url(#f); }
        #ld { color-scheme: dark; background-image: light-dark(linear-gradient(#ff0000, #ff0000), linear-gradient(#008000, #008000)); }
    </style>
    <svg width="0" height="0" style="position:absolute">
        <defs>
            <clipPath id="c"><rect x="0" y="0" width="20" height="40"/></clipPath>
            <mask id="m"><rect x="0" y="0" width="40" height="20" fill="#ffffff"/></mask>
            <filter id="f">
                <feColorMatrix type="matrix" values="0 0 0 0 0  0 0 0 0 1  0 0 0 0 0  0 0 0 1 0"/>
            </filter>
        </defs>
    </svg>
    <div class="row">
        <div id="clip" class="box"></div>
        <div id="mask" class="box"></div>
        <div id="filt" class="box"></div>
        <div id="ld" class="box"></div>
    </div>"##;
    let (_, pic) = layout_and_render_html(html, (160, 40), None, Some([1.; 4]));
    // 1. clip-path: url(#c) -> left half red (x=10), right half clipped to white (x=30).
    assert_eq!(pixel(&pic, 10, 20), [255, 0, 0, 255]);
    assert_eq!(pixel(&pic, 30, 20), [255, 255, 255, 255]);
    // 2. mask-image: url(#m) -> top half blue (x=60, y=10), bottom half masked to white (x=60, y=30).
    assert_eq!(pixel(&pic, 60, 10), [0, 0, 255, 255]);
    assert_eq!(pixel(&pic, 60, 30), [255, 255, 255, 255]);
    // 3. filter: url(#f) -> red box mapped to pure green by feColorMatrix (x=100, y=20).
    assert_eq!(pixel(&pic, 100, 20), [0, 255, 0, 255]);
    // 4. light-dark(<image>, <image>) under color-scheme: dark -> green gradient (x=140, y=20).
    assert_eq!(pixel(&pic, 140, 20), [0, 128, 0, 255]);
}

#[test]
fn focus_visible_paints_default_ring_unless_author_overrides_outline() {
    let html = r#"<style>
        body { margin: 0; background: #ffffff; }
        button { width: 40px; height: 20px; border: 0; background: #eeeeee; margin: 10px; }
        #none:focus-visible { outline: none; }
        a { display: inline; text-decoration: none; color: #000000; }
    </style>
    <button id="btn">OK</button>
    <button id="none">NO</button>
    <div style="margin: 10px"><a id="lnk" href="https://example.test">Link</a></div>"#;
    // Focus `#btn` via keyboard navigation (or direct focus before pointer input -> `:focus-visible`).
    let (list_btn, pic_btn) = layout_and_render_html(
        html,
        (160, 80),
        Some("document.getElementById('btn').focus();"),
        Some([1.; 4]),
    );
    let has_focus_ring = |pic: &Pixmap, x0: u32, y0: u32, x1: u32, y1: u32| {
        (y0..y1).any(|y| {
            (x0..x1).any(|x| {
                let [r, g, b, a] = pixel(pic, x, y);
                a > 200 && b > 150 && b > r.saturating_add(80) && g < 150
            })
        })
    };
    assert!(
        has_focus_ring(&pic_btn, 4, 4, 56, 36),
        "expected blue :focus-visible ring pixels around focused #btn (items={})",
        list_btn.items.len()
    );

    // Author `outline: none` suppresses the ring around `#none`.
    let (_, pic_none) = layout_and_render_html(
        html,
        (160, 80),
        Some("document.getElementById('none').focus();"),
        Some([1.; 4]),
    );
    assert!(
        !has_focus_ring(&pic_none, 0, 0, 160, 80),
        "expected no focus ring when author sets outline: none"
    );

    // Inline `<a href>` matching `:focus-visible` paints a focus ring around its inline span.
    let (_, pic_lnk) = layout_and_render_html(
        html,
        (160, 80),
        Some("document.getElementById('lnk').focus();"),
        Some([1.; 4]),
    );
    assert!(
        has_focus_ring(&pic_lnk, 4, 35, 90, 78),
        "expected blue :focus-visible ring pixels around focused inline <a>"
    );
}

struct BlockGlyphRaster;
impl GlyphRaster for BlockGlyphRaster {
    fn glyph(&self, _font: FontKey, _glyph: u32, _size: f32) -> Option<Arc<GlyphMask>> {
        Some(Arc::new(GlyphMask {
            left: 1,
            top: -12,
            width: 10,
            height: 12,
            coverage: vec![255; 10 * 12],
        }))
    }
}

#[test]
fn vertical_writing_mode_text_paints_vertically_in_screenshot() {
    let html = r#"<style>
        body { margin: 0; background: #ffffff; }
        #vrl {
            position: absolute; left: 0; top: 0; width: 80px; height: 140px;
            writing-mode: vertical-rl; font-size: 16px; line-height: 20px; color: #ff0000;
        }
        #vlr {
            position: absolute; left: 90px; top: 0; width: 80px; height: 140px;
            writing-mode: vertical-lr; font-size: 16px; line-height: 20px; color: #0000ff;
        }
        #sw {
            position: absolute; left: 180px; top: 0; width: 40px; height: 140px;
            writing-mode: vertical-rl; text-orientation: sideways;
            font-size: 16px; line-height: 20px; color: #008000;
        }
    </style>
    <div id="vrl">ABCD</div>
    <div id="vlr">」「「</div>
    <div id="sw">ABCD</div>"#;

    let (list, _) = layout_and_render_html(html, (240, 140), None, Some([1.; 4]));
    let orientations: Vec<verve_layout::GlyphOrientation> = list
        .items
        .iter()
        .filter_map(|item| match item {
            PaintItem::Glyphs { orientation, .. } => Some(*orientation),
            _ => None,
        })
        .collect();
    assert!(
        orientations.contains(&verve_layout::GlyphOrientation::VerticalUpright)
            && orientations.contains(&verve_layout::GlyphOrientation::VerticalSideways),
        "expected vertical glyph orientations in display list, got {orientations:?}"
    );

    let pic = render_with_text(
        &list,
        &ImageTable::default(),
        &VideoFrameTable::default(),
        (240, 140),
        Some([1.; 4]),
        &|_| None,
        &BlockGlyphRaster,
    )
    .expect("vertical text pixmap");

    // Measure bounding box of red pixels (#vrl: vertical-rl right column) and blue pixels (#vlr: vertical-lr left column).
    let color_bbox = |pred: &dyn Fn([u8; 4]) -> bool| -> Option<(u32, u32, u32, u32)> {
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (u32::MAX, u32::MAX, 0, 0);
        for y in 0..140 {
            for x in 0..240 {
                if pred(pixel(&pic, x, y)) {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        (min_x <= max_x).then_some((min_x, min_y, max_x, max_y))
    };

    let (rx0, ry0, rx1, ry1) =
        color_bbox(&|[r, g, b, _]| r > 200 && g < 50 && b < 50).expect("red #vrl ink");
    // In vertical-rl, ink must sit in the right column (x >= 55) and extend taller than wide!
    assert!(
        rx0 >= 55 && rx1 <= 85 && (ry1 - ry0) > (rx1 - rx0),
        "vertical-rl text must paint vertically down right column: bbox=({rx0},{ry0})..({rx1},{ry1})"
    );

    let (bx0, by0, bx1, by1) =
        color_bbox(&|[r, g, b, _]| b > 200 && r < 50 && g < 50).expect("blue #vlr ink");
    // In vertical-lr (starting at x=90), ink must sit in the left column (x in 90..115) and extend vertically!
    assert!(
        bx0 >= 88 && bx1 <= 115 && (by1 - by0) > (bx1 - bx0),
        "vertical-lr text must paint vertically down left column: bbox=({bx0},{by0})..({bx1},{by1})"
    );

    let (gx0, gy0, gx1, gy1) =
        color_bbox(&|[r, g, b, _]| g > 100 && r < 50 && b < 50).expect("green #sw ink");
    // Sideways vertical text must also advance vertically downward (taller than wide)!
    assert!(
        gx0 >= 180 && (gy1 - gy0) > (gx1 - gx0),
        "sideways vertical text must paint vertically: bbox=({gx0},{gy0})..({gx1},{gy1})"
    );
}
