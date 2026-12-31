//! Pictures in the layout: the size an `<img>` takes from its picture, where `object-fit` puts
//! the picture, and the tiles of `background-image: url()`. The pictures are `data:` PNGs, which
//! the document reads at once.

use crate::common::{Laid, lay_out, on_page};
use verve_layout::{Fill, ObjectFit, PaintItem, key_for_url};

const RESET: &str = "<style>html,body{margin:0} img{display:block}</style>";
const P4X2: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAQAAAACCAYAAAB/qH1jAAAAEklEQVR4nGP4z8DwHxkzoAsAAA8hD/EEN8afAAAAAElFTkSuQmCC";
const P40X20: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAACgAAAAUCAYAAAD/Rn+7AAAAL0lEQVR4nO3OMQ0AAAjAsPk3DSrIOHb0LwPzGXagYEE7ULCgHShY0A4ULGgHCl5biXs6G0TdvUkAAAAASUVORK5CYII=";

fn page(html: &str) -> Laid {
    lay_out(&format!("{RESET}{html}"), "")
}

fn image_of(page: &Laid, id: &str) -> (verve_dom::Rect, verve_dom::Rect, ObjectFit) {
    page.items_of(id)
        .into_iter()
        .find_map(|item| match item {
            PaintItem::Image {
                bounds, clip, fit, ..
            } => Some((bounds, clip, fit)),
            _ => None,
        })
        .expect("the picture is in the list")
}

fn rounded(rect: verve_dom::Rect) -> [i32; 4] {
    [rect.x, rect.y, rect.width, rect.height].map(|v| v.round() as i32)
}

// The sizes below are what Electron 39.8.10 (Chromium 142) laid out for the same markup with a
// 4x2 picture: `getBoundingClientRect()` of each `<img>`.
#[test]
fn flex_images_follow_the_used_main_size_and_respect_explicit_cross_sizes() {
    on_page(|| {
        let laid = page(&format!(
            r#"<style>
                 div {{ display:flex; width:80px; height:60px; align-items:start }}
                 img {{ flex:0 0 30px; min-width:0; min-height:0 }}
               </style>
               <div><img id="row" src="{P4X2}"><img id="fixed" height="10" src="{P4X2}"></div>
               <div style="flex-direction:column"><img id="column" src="{P4X2}"></div>
               <div><img id="grow" style="flex-grow:1" src="{P4X2}"></div>
               <div><img id="stretch" style="align-self:stretch" src="{P4X2}"></div>"#
        ));
        for (id, size) in [
            ("row", [30., 15.]),
            ("fixed", [30., 10.]),
            ("column", [60., 30.]),
            ("grow", [80., 40.]),
            ("stretch", [30., 60.]),
        ] {
            assert_eq!(laid.rect(id)[2..], size, "{id}");
        }
    });
}

#[test]
fn flex_basis_ignores_main_limits_but_transfers_cross_limits() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 section { display:flex; width:300px; height:300px; align-items:start }
                 section > * { min-width:0; min-height:0 }
                 article { width:300px; height:300px }
               </style>
               <section><canvas id="row" width="300" height="10" style="max-width:100px"></canvas>
                 <div id="rest"><article></article></div></section>
               <section style="flex-direction:column">
                 <canvas id="column" width="10" height="300" style="max-height:100px"></canvas>
                 <div id="below"><article></article></div></section>
               <section><canvas id="cross" width="300" height="150" style="max-height:50px"></canvas>
                 <div id="other"><article></article></div></section>"#,
        );
        assert_eq!(laid.rect("row")[2], 100.);
        assert_eq!(laid.rect("rest")[2], 200.);
        assert_eq!(laid.rect("column")[3], 100.);
        assert_eq!(laid.rect("below")[3], 200.);
        assert_eq!(laid.rect("cross")[2], 75.);
        assert_eq!(laid.rect("other")[2], 225.);
    });
}

#[test]
fn an_img_is_as_big_as_its_picture_and_keeps_its_ratio() {
    on_page(|| {
        let page = page(&format!(
            r#"<img id="a" src="{P4X2}"><img id="b" src="{P4X2}" width="100">
               <img id="c" src="{P4X2}" height="20"><img id="d" src="{P4X2}" style="max-width:2px">
               <img id="e" src="{P4X2}" width="100" height="100"><img id="f" src="{P4X2}" style="width:50%">"#
        ));
        assert_eq!(page.rect("a")[2..], [4., 2.]);
        assert_eq!(page.rect("b")[2..], [100., 50.]);
        assert_eq!(page.rect("c")[2..], [40., 20.]);
        assert_eq!(page.rect("d")[2..], [2., 1.]);
        assert_eq!(page.rect("e")[2..], [100., 100.]);
        assert_eq!(page.rect("f")[2..], [400., 200.]);
    });
}

#[test]
fn an_img_without_a_picture_is_what_its_attributes_say() {
    on_page(|| {
        let page = page(
            r#"<img id="a" src="http://127.0.0.1:9/none.png" width="100" height="50">
               <img id="b" width="30"><img id="c" alt="">"#,
        );
        assert_eq!(page.rect("a")[2..], [100., 50.]);
        assert_eq!(page.rect("b")[2], 30.);
        assert_eq!(page.rect("c")[2..], [0., 0.]);
    });
}

#[test]
fn the_picture_is_drawn_into_the_fitted_rectangle_and_cut_to_the_content_box() {
    on_page(|| {
        let page = page(&format!(
            r#"<img id="a" src="{P40X20}" style="width:100px;height:100px;object-fit:contain">
               <img id="b" src="{P40X20}" style="width:100px;height:100px;object-fit:cover;object-position:0 0">
               <img id="c" src="{P40X20}" style="width:100px;height:100px;object-fit:none;padding:5px">"#
        ));
        let (bounds, clip, fit) = image_of(&page, "a");
        assert_eq!(rounded(bounds), [0, 25, 100, 50]);
        assert_eq!(rounded(clip), [0, 0, 100, 100]);
        assert_eq!(fit, ObjectFit::Contain);
        let (bounds, clip, _) = image_of(&page, "b");
        assert_eq!(rounded(bounds), [0, 100, 200, 100]);
        assert_eq!(rounded(clip), [0, 100, 100, 100]);
        // `padding: 5px` on a content-box image: a 100x100 content box inside 110x110.
        let (bounds, clip, _) = image_of(&page, "c");
        assert_eq!(rounded(clip), [5, 205, 100, 100]);
        assert_eq!(rounded(bounds), [35, 245, 40, 20]);
        let key = key_for_url(P40X20);
        assert!(
            page.list().items.iter().any(
                |item| matches!(item, PaintItem::Image { image, frame: 0, .. } if *image == key)
            )
        );
    });
}

fn picture_fill(page: &Laid, id: &str) -> Fill {
    page.items_of(id)
        .into_iter()
        .find_map(|item| match item {
            PaintItem::Box(b) => b
                .extra_fills()
                .iter()
                .find(|fill| matches!(fill, Fill::Picture { .. }))
                .cloned(),
            _ => None,
        })
        .expect("a picture layer")
}

#[test]
fn a_background_image_is_tiled_over_the_box() {
    on_page(|| {
        let page = page(&format!(
            r#"<div id="a" style="width:100px;height:50px;background:url({P40X20})"></div>
               <div id="b" style="width:100px;height:50px;background:url({P40X20}) no-repeat center / cover"></div>
               <div id="c" style="width:100px;height:50px;background-image:url({P40X20});background-repeat:repeat-x;background-size:20px auto"></div>"#
        ));
        let Fill::Picture {
            area,
            tile,
            step,
            count,
            ..
        } = picture_fill(&page, "a")
        else {
            unreachable!()
        };
        assert_eq!(rounded(area), [0, 0, 100, 50]);
        assert_eq!(rounded(tile), [0, 0, 40, 20]);
        assert_eq!((step, count), ([40., 20.], [3, 3]));
        // `cover` makes a 100x50 tile of the 2:1 picture, so one tile sits in the middle.
        let Fill::Picture { tile, count, .. } = picture_fill(&page, "b") else {
            unreachable!()
        };
        assert_eq!(rounded(tile), [0, 0, 100, 50]);
        assert_eq!(count, [1, 1]);
        let Fill::Picture {
            tile, step, count, ..
        } = picture_fill(&page, "c")
        else {
            unreachable!()
        };
        assert_eq!(rounded(tile), [0, 0, 20, 10]);
        assert_eq!((step[0], count), (20., [5, 1]));
    });
}

// Observed in Electron 39.8.10 (Chromium 142), DPR 1, `getBoundingClientRect()` of the same markup
// (DPR 1).
#[test]
fn a_css_height_makes_the_width_by_the_ratio() {
    on_page(|| {
        let page = page(&format!(
            r#"<img id="a" src="{P4X2}" style="height:50px">
               <div style="width:400px"><img id="b" src="{P4X2}" width="800" height="400" style="max-width:100%;height:auto"></div>
               <img id="c" src="{P40X20}" style="max-height:10px">
               <img id="d" src="{P40X20}" style="min-height:40px">"#
        ));
        assert_eq!(page.rect("a")[2..], [100., 50.]);
        assert_eq!(page.rect("b")[2..], [400., 200.]);
        assert_eq!(page.rect("c")[2..], [20., 10.]);
        assert_eq!(page.rect("d")[2..], [80., 40.]);
    });
}

// Inline is an `<img>`'s default display, and atoms take their own path through layout.
#[test]
fn an_inline_img_is_sized_like_a_block_one() {
    on_page(|| {
        let page = lay_out(
            &format!(
                r#"<style>html,body{{margin:0}}</style>
                   <img id="a" src="{P4X2}"><img id="b" src="{P4X2}" width="100">
                   <img id="c" src="{P4X2}" style="height:50px">
                   <img id="d" src="{P40X20}" style="max-height:10px">"#
            ),
            "",
        );
        assert_eq!(page.rect("a")[2..], [4., 2.]);
        assert_eq!(page.rect("b")[2..], [100., 50.]);
        assert_eq!(page.rect("c")[2..], [100., 50.]);
        assert_eq!(page.rect("d")[2..], [20., 10.]);
    });
}

// Observed in Electron 39.8.10 (Chromium 142), DPR 1, with a 40x20 picture: a side that was given
// is not scaled by a limit on the other one, and with neither given the limits cut the size by
// the table of CSS 2.1, 10.4.
#[test]
fn a_given_side_keeps_its_size_against_a_limit_on_the_other() {
    on_page(|| {
        let page = page(&format!(
            r#"<img id="a" src="{P40X20}" width="40" style="max-height:10px">
               <img id="b" src="{P40X20}" style="width:40px;min-height:40px">
               <img id="c" src="{P40X20}" width="100" height="100" style="max-width:50px">
               <div style="width:10px"><img id="d" src="{P40X20}" height="20" style="max-width:100%"></div>
               <img id="e" src="{P40X20}" style="max-width:10px;max-height:4px">
               <img id="f" src="{P40X20}" style="min-height:40px">
               <div style="width:400px"><img id="g" src="{P40X20}" width="800" height="400" style="max-width:100%"></div>"#
        ));
        assert_eq!(page.rect("a")[2..], [40., 10.]);
        assert_eq!(page.rect("b")[2..], [40., 40.]);
        assert_eq!(page.rect("c")[2..], [50., 100.]);
        assert_eq!(page.rect("d")[2..], [10., 20.]);
        assert_eq!(page.rect("e")[2..], [8., 4.]);
        assert_eq!(page.rect("f")[2..], [80., 40.]);
        assert_eq!(page.rect("g")[2..], [400., 400.]);
    });
}

#[test]
fn a_percentage_padding_sets_where_a_background_starts_with_content_box_origin() {
    on_page(|| {
        let page = page(&format!(
            r#"<div id="a" style="width:100px;height:50px;padding:10%;box-sizing:content-box;background:url({P40X20}) no-repeat;background-origin:content-box"></div>"#
        ));
        let Fill::Picture { tile, .. } = picture_fill(&page, "a") else {
            unreachable!()
        };
        // 10% of the 800px body is 80px: the picture starts at the content box.
        assert_eq!(rounded(tile), [80, 80, 40, 20]);
    });
}

#[test]
fn an_inline_svg_is_a_vector_picture_and_two_copies_are_one_drawing() {
    on_page(|| {
        let page = page(
            r#"<div style="color:green">
                 <svg width="40" height="20" viewBox="0 0 20 10"><path d="M0 0h10v5z" fill="currentColor"/></svg>
                 <svg width="40" height="20" viewBox="0 0 20 10"><path d="M0 0h10v5z" fill="currentColor"/></svg>
               </div>"#,
        );
        let list = page.list();
        let keys: Vec<_> = list
            .items
            .iter()
            .filter_map(|item| match item {
                PaintItem::Image { image, bounds, .. } => Some((*image, rounded(*bounds))),
                _ => None,
            })
            .collect();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].0, keys[1].0, "the same text is the same key");
        assert_eq!(keys[0].1[2..], [40, 20]);
        assert_eq!(list.vectors.len(), 1);
        let text = String::from_utf8(list.vectors[0].source.to_vec()).expect("text");
        // The size is the laid-out one, `currentColor` has the computed `color` to resolve against.
        assert!(
            text.contains("width=\"40\"") && text.contains("height=\"20\""),
            "{text}"
        );
        assert!(text.contains("color:rgb(0, 128, 0)"), "{text}");
        assert_eq!(list.vectors[0].key, keys[0].0);
    });
}

#[test]
fn inline_svg_prefers_cascaded_paint_over_raw_presentation_attributes() {
    on_page(|| {
        let page = page(
            r#"<svg width="20" height="20" fill="red">
                <rect width="20" height="20" fill="blue" style="fill: red"/>
               </svg>"#,
        );
        let list = page.list();
        let source = &list.vectors[0].source;
        let text = std::str::from_utf8(source).expect("SVG");
        let rect = text.split_once("<rect").expect("rect").1;
        assert!(rect.contains("style=\"fill:rgb(255, 0, 0);\""), "{text}");
    });
}

#[test]
fn the_elements_inside_a_drawing_have_the_boxes_the_drawing_gives_them() {
    on_page(|| {
        let page = page(
            r#"<svg id="s" width="200" height="100" viewBox="0 0 100 50" style="position:absolute;left:10px;top:20px">
                 <rect id="r" x="10" y="5" width="30" height="20" fill="red" stroke="blue" stroke-width="4"/>
                 <g id="g" transform="translate(50,10)"><circle id="c" cx="10" cy="10" r="8"/></g>
               </svg>"#,
        );
        // The same numbers Electron 39.8.10 gave for this markup: `getBoundingClientRect` has the
        // viewBox scale, the transform and the page offset in it and leaves out the stroke.
        assert_eq!(page.rect("r"), [30., 30., 60., 40.]);
        assert_eq!(page.rect("g"), [114., 44., 32., 32.]);
        assert_eq!(page.rect("c"), [114., 44., 32., 32.]);
        let boxes: std::collections::HashMap<_, _> = page.engine.svg_boxes().collect();
        // `getBBox` is in the units of the drawing and leaves out the element's own transform.
        assert_eq!(
            boxes[&page.node("r")],
            verve_dom::Rect::new(10., 5., 30., 20.)
        );
        assert_eq!(
            boxes[&page.node("g")],
            verve_dom::Rect::new(2., 2., 16., 16.)
        );
        assert_eq!(
            boxes[&page.node("s")],
            verve_dom::Rect::new(10., 5., 58., 23.)
        );
        // No box of its own for anything in a drawing, and the drawing itself is where it is.
        assert_eq!(page.rect("s"), [10., 20., 200., 100.]);
    });
}

fn vector_text(page: &Laid) -> String {
    let list = page.list();
    String::from_utf8(list.vectors[0].source.to_vec()).expect("text")
}

#[test]
fn a_use_of_a_symbol_outside_the_drawing_is_copied_in() {
    on_page(|| {
        let page = page(
            r##"<svg style="display:none"><symbol id="sym" viewBox="0 0 10 10"><rect width="10" height="10" fill="#0f0"/></symbol></svg>
                <svg width="10" height="10"><use href="#sym" width="10" height="10"/></svg>"##,
        );
        let text = vector_text(&page);
        assert!(text.contains("<defs><symbol"), "{text}");
        assert_eq!(first_pixel(&text), [0, 255, 0, 255], "{text}");
    });
}

#[test]
fn svg_symbol_instances_inherit_current_color() {
    on_page(|| check_symbol_colors("currentColor"));
}

#[test]
fn svg_symbol_instances_inherit_lowercase_currentcolor() {
    on_page(|| check_symbol_colors("currentcolor"));
}

fn check_symbol_colors(fill: &str) {
    let page = page(&format!(
        r##"<style>
              span {{ display:flex }}
              .svg-icon {{ display:flex; position:relative; fill:{fill} }}
              use {{ display:block }}
            </style>
            <svg style="display:none"><symbol id="tile" viewBox="0 0 10 10">
              <path d="M0 0H10V10H0Z"/>
            </symbol></svg>
            <span style="color:#32c3c3"><svg class="svg-icon" width="10" height="10"><use href="#tile" width="10" height="10"/></svg></span>
            <span style="color:blue"><svg class="svg-icon" width="10" height="10"><use href="#tile" width="10" height="10"/></svg></span>"##
    ));
    let list = page.list();
    // 按绘制顺序查找实例，避免依赖矢量资源表的存储顺序。
    let mut pixels = Vec::new();
    for item in list.items.iter() {
        if let PaintItem::Image { image, .. } = item {
            let vector = list.vectors.iter().find(|v| v.key == *image).expect("SVG");
            pixels.push(first_pixel(
                std::str::from_utf8(&vector.source).expect("UTF-8 SVG source"),
            ));
        }
    }
    assert_eq!(pixels, [[195, 195, 50, 255], [255, 0, 0, 255]], "{fill}");
}

#[test]
fn svg_paint_keywords_preserve_fragment_names() {
    on_page(|| {
        let page = page(
            r##"<svg width="10" height="10" style="color:lime">
                  <defs><linearGradient id="currentcolor"><stop stop-color="red"/></linearGradient></defs>
                  <rect width="10" height="10" fill="url(#currentcolor)"/>
                  <path d="M1 0V10" fill="CURRENTCOLOR" style="stroke:CuRrEnTcOlOr;stroke-width:2"/>
                </svg>"##,
        );
        let text = vector_text(&page);
        assert!(text.contains(r#"id="currentcolor""#), "{text}");
        assert!(text.contains("url(#currentcolor)"), "{text}");
        assert!(text.contains(r#"fill="currentColor""#), "{text}");
        assert!(text.contains("stroke:currentColor;"), "{text}");
        assert_eq!(first_pixel(&text), [0, 255, 0, 255], "{text}");
    });
}

#[test]
fn attributes_without_a_namespace_or_a_valid_name_do_not_blank_the_drawing() {
    on_page(|| {
        let page = page(
            r##"<svg width="10" height="10" xmlns:sketch="http://x" sketch:type="a" @click="f" :class="c" x-on:click="g"><rect width="10" height="10" fill="red"/></svg>"##,
        );
        let text = vector_text(&page);
        assert!(
            !text.contains("sketch") && !text.contains("@click"),
            "{text}"
        );
        let bytes = verve_layout::rasterize_svg(text.as_bytes(), 10, 10).expect("it parses");
        assert_eq!(&bytes[..4], &[0, 0, 255, 255]);
    });
}

#[test]
fn the_opacity_of_the_svg_box_is_applied_once() {
    on_page(|| {
        let page = page(
            r#"<svg width="10" height="10" style="opacity:.5"><rect width="10" height="10"/></svg>"#,
        );
        assert!(!vector_text(&page).contains("opacity"));
    });
}

#[test]
fn fill_and_stroke_set_on_an_html_ancestor_reach_the_drawing() {
    on_page(|| {
        let page = page(
            r#"<style>.btn{fill:red;stroke:blue;stroke-width:3}</style>
               <div class="btn"><svg width="10" height="10"><rect width="10" height="10"/></svg></div>"#,
        );
        let text = vector_text(&page);
        assert!(text.contains("fill:rgb(255, 0, 0)"), "{text}");
        assert!(
            text.contains("stroke-width:3px") || text.contains("stroke-width:3"),
            "{text}"
        );
    });
}

/// The first pixel of the drawing in `text`, 10 by 10, as BGRA.
fn first_pixel(text: &str) -> [u8; 4] {
    let bytes = verve_layout::rasterize_svg(text.as_bytes(), 10, 10).expect("it parses");
    [bytes[0], bytes[1], bytes[2], bytes[3]]
}

// What Electron 39.8.10 painted for these (probe p35-review4\probe\out-svg.json).
#[test]
fn inherited_painting_properties_do_not_beat_the_attributes_of_the_elements() {
    on_page(|| {
        let blue = [255, 0, 0, 255];
        let under_div = page(
            r#"<div style="fill:red"><svg width="10" height="10"><rect width="10" height="10" fill="blue"/></svg></div>"#,
        );
        assert_eq!(first_pixel(&vector_text(&under_div)), blue);
        let logo = page(
            r##"<style>.logo{fill:currentColor;color:red}</style><svg class="logo" width="10" height="10"><rect width="10" height="10" fill="#00f"/></svg>"##,
        );
        assert_eq!(first_pixel(&vector_text(&logo)), blue);
        let stroked = page(
            r#"<div style="stroke:red;stroke-width:20px"><svg width="10" height="10"><rect width="10" height="10" fill="none" stroke-width="0"/></svg></div>"#,
        );
        assert_eq!(
            first_pixel(&vector_text(&stroked))[3],
            0,
            "nothing is drawn"
        );
    });
}

#[test]
fn a_filter_on_the_svg_root_is_applied_by_the_drawing() {
    on_page(|| {
        let page = page(
            r#"<svg width="10" height="10" style="filter:invert(1)"><rect width="10" height="10" fill="red"/></svg>"#,
        );
        // Cyan, as BGRA.
        assert_eq!(first_pixel(&vector_text(&page)), [255, 255, 0, 255]);
    });
}

#[test]
fn elements_of_another_vocabulary_are_left_out_and_the_drawing_still_draws() {
    on_page(|| {
        let page = page(
            r#"<svg width="10" height="10"><sodipodi:namedview id="base"/><metadata><rdf:RDF><cc:Work/></rdf:RDF></metadata><rect width="10" height="10" fill="lime"/></svg>"#,
        );
        let text = vector_text(&page);
        assert!(
            !text.contains("sodipodi") && !text.contains("rdf:"),
            "{text}"
        );
        assert_eq!(first_pixel(&text), [0, 255, 0, 255]);
    });
}

#[test]
fn a_mask_image_layer_has_the_picture_that_arrived() {
    on_page(|| {
        let page = page(&format!(
            r#"<div id="a" style="width:100px;height:50px;background:#000;mask-image:url({P40X20});mask-repeat:no-repeat;mask-size:20px 10px"></div>
               <div id="b" style="width:100px;height:50px;background:#000;-webkit-mask:url({P40X20}) center / 40px 20px no-repeat"></div>"#
        ));
        let key = key_for_url(P40X20);
        for id in ["a", "b"] {
            let list = page.list();
            let mask = list
                .items
                .iter()
                .find_map(|item| match item {
                    PaintItem::PushMask(mask) if mask.bounds.y == page.rect(id)[1] => Some(mask),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("a mask group for {id}"));
            assert_eq!(mask.layers.len(), 1, "{id}");
            let [Fill::Picture { image, tile, .. }] = &mask.layers[0].fills[..] else {
                panic!("{id}: {:?}", mask.layers[0].fills);
            };
            assert_eq!(*image, key, "{id}");
            assert_eq!(
                rounded(*tile)[2..],
                if id == "a" { [20, 10] } else { [40, 20] },
                "{id}"
            );
        }
    });
}

#[test]
fn a_drawing_with_only_a_viewbox_is_as_big_as_fits_the_area() {
    on_page(|| {
        // Obsidian's search icon: `%27` quotes, a `viewBox` and no width or height.
        let svg = "data:image/svg+xml,<svg xmlns=%27http://www.w3.org/2000/svg%27 viewBox=%270 0 24 24%27 fill=%27none%27 stroke=%27currentColor%27 stroke-width=%272%27><circle cx=%2711%27 cy=%2711%27 r=%278%27></circle></svg>";
        let page = page(&format!(
            r#"<div id="a" style="width:16px;height:16px;background:#000;-webkit-mask-image:url('{svg}');-webkit-mask-repeat:no-repeat"></div>
               <div id="b" style="width:60px;height:40px;background:#000;background-image:url('{svg}');background-repeat:no-repeat"></div>"#
        ));
        let list = page.list();
        let mask = list
            .items
            .iter()
            .find_map(|item| match item {
                PaintItem::PushMask(mask) => Some(mask),
                _ => None,
            })
            .expect("a mask group");
        let [Fill::Picture { tile, .. }] = &mask.layers[0].fills[..] else {
            panic!("{:?}", mask.layers[0].fills);
        };
        assert_eq!(rounded(*tile)[2..], [16, 16]);
        let Fill::Picture { tile, .. } = picture_fill(&page, "b") else {
            unreachable!()
        };
        assert_eq!(rounded(tile)[2..], [40, 40]);
    });
}

#[test]
fn video_and_audio_fallback_children_are_not_laid_out_or_painted() {
    on_page(|| {
        let page = page(
            r#"<video id="v" width="120" height="80">Your browser does not support video</video><audio id="a" controls>Your browser does not support audio</audio><video style="display:inline">Inline fallback</video>"#,
        );
        let list = page.list();
        let has_text = list
            .items
            .iter()
            .any(|item| matches!(item, PaintItem::Glyphs { .. }));
        assert!(
            !has_text,
            "fallback text inside <video>/<audio> must not be painted"
        );
        assert_eq!(page.rect("v")[2], 120.);
        assert_eq!(page.rect("v")[3], 80.);
    });
}

#[test]
fn video_emits_paint_item_video_and_time_updates_keep_display_list_revision() {
    on_page(|| {
        let mut page = page(&format!(
            r#"<video id="v" poster="{P40X20}" src="https://media.test/clip.mp4" width="160" height="90"></video>"#
        ));
        let node = page.node("v");
        let cmds = page.document.take_media_commands();
        let generation = cmds[0].generation;
        // Before FrameReady, <video> falls back to its poster PaintItem::Image.
        assert!(
            page.items_of("v")
                .iter()
                .any(|item| matches!(item, PaintItem::Image { .. }))
        );
        page.document
            .media_update(
                &mut page.runtime,
                node,
                generation,
                verve_dom::MediaUpdate::Metadata {
                    duration: 10.,
                    width: 320,
                    height: 180,
                    seekable: true,
                },
            )
            .expect("metadata");
        page.document
            .media_update(
                &mut page.runtime,
                node,
                generation,
                verve_dom::MediaUpdate::FrameReady,
            )
            .expect("frame ready");
        let u1 = page.document.update();
        page.engine.update(&u1.snapshot, &u1.changes);
        let list1 = page.engine.display_list();
        assert!(
            list1
                .items
                .iter()
                .any(|item| matches!(item, PaintItem::Video { node: n, .. } if *n == node)),
            "ready video must emit PaintItem::Video"
        );
        // Playback time progression must NOT bump DisplayList::revision.
        page.document
            .media_update(
                &mut page.runtime,
                node,
                generation,
                verve_dom::MediaUpdate::Time { current_time: 1.5 },
            )
            .expect("time update");
        let u2 = page.document.update();
        page.engine.update(&u2.snapshot, &u2.changes);
        let list2 = page.engine.display_list();
        assert_eq!(list2.revision, list1.revision);
    });
}

#[test]
fn controls_time_updates_repaint_the_bar_without_a_layout() {
    on_page(|| {
        let mut page = page(&format!(
            r#"<p>before</p><video id="v" controls poster="{P40X20}" src="https://media.test/clip.mp4" width="160" height="90"></video><p>after</p>"#
        ));
        let node = page.node("v");
        let cmds = page.document.take_media_commands();
        let generation = cmds[0].generation;
        for update in [
            verve_dom::MediaUpdate::Metadata {
                duration: 10.,
                width: 320,
                height: 180,
                seekable: true,
            },
            verve_dom::MediaUpdate::FrameReady,
        ] {
            page.document
                .media_update(&mut page.runtime, node, generation, update)
                .expect("media update");
        }
        let u1 = page.document.update();
        page.engine.update(&u1.snapshot, &u1.changes);
        let list1 = page.engine.display_list();

        // Playback moves the bar's progress: the bar is painted again, nothing is laid out.
        page.document
            .media_update(
                &mut page.runtime,
                node,
                generation,
                verve_dom::MediaUpdate::Time { current_time: 5. },
            )
            .expect("time update");
        let u2 = page.document.update();
        let stats = page.engine.update_with_stats(&u2.snapshot, &u2.changes);
        assert!(!stats.full, "a controls bar update is no full layout");
        assert_eq!(stats.relayout_nodes, 0, "and lays nothing out");
        let list2 = page.engine.display_list();
        assert_ne!(list2.revision, list1.revision, "the bar is painted again");
        let shown_time = list2.items.iter().find_map(|item| match item {
            PaintItem::Control(ctrl) if ctrl.node == node => match ctrl.kind {
                verve_layout::ControlKind::MediaBar(bar) => Some(bar.current_time),
                _ => None,
            },
            _ => None,
        });
        assert_eq!(shown_time, Some(5.), "the bar shows the new time");
    });
}

#[test]
fn audio_controls_defaults_to_300x54_and_emits_media_bar_control() {
    on_page(|| {
        let page = page(
            r#"<audio id="a" controls></audio><video id="v" controls width="240" height="120"></video>"#,
        );
        assert_eq!(page.rect("a")[2..], [300., 54.]);
        let list = page.list();
        let audio_node = page.node("a");
        let video_node = page.node("v");
        let has_audio_bar = list.items.iter().any(|item| {
            matches!(
                item,
                PaintItem::Control(ctrl)
                    if ctrl.node == audio_node
                        && matches!(ctrl.kind, verve_layout::ControlKind::MediaBar(bar) if !bar.is_video)
            )
        });
        let has_video_bar = list.items.iter().any(|item| {
            matches!(
                item,
                PaintItem::Control(ctrl)
                    if ctrl.node == video_node
                        && matches!(ctrl.kind, verve_layout::ControlKind::MediaBar(bar) if bar.is_video)
            )
        });
        assert!(has_audio_bar, "<audio controls> should emit MediaBar");
        assert!(has_video_bar, "<video controls> should emit MediaBar");
    });
}

#[test]
fn inline_svg_fills_definite_container_and_respects_viewbox_ratio() {
    on_page(|| {
        let page = page(
            r#"
            <a id="btn" style="display:inline-block;width:40px;height:40px;padding:8px;box-sizing:border-box">
                <svg id="icon" viewBox="0 0 24 24"><circle cx="12" cy="12" r="6"/></svg>
            </a>
            <div style="width:200px"><svg id="resp" viewBox="0 0 100 50"></svg></div>
            <svg id="one_w" viewBox="0 0 48 24" style="width:40px"></svg>
            <svg id="one_h" viewBox="0 0 48 24" style="height:20px"></svg>
            <div style="width:100px;height:60px"><svg id="pct" width="50%" height="100%" viewBox="0 0 24 24"></svg></div>
            "#,
        );
        assert_eq!(page.rect("icon")[2..], [24., 24.]);
        assert_eq!(page.rect("resp")[2..], [200., 100.]);
        assert_eq!(page.rect("one_w")[2..], [40., 20.]);
        assert_eq!(page.rect("one_h")[2..], [40., 20.]);
        assert_eq!(page.rect("pct")[2..], [50., 60.]);
    });
}

#[test]
fn audio_ignores_html_dimension_attrs_and_media_bar_shows_requested_state() {
    on_page(|| {
        let mut page = page(
            r#"
            <audio id="a1" controls width="500" height="200"></audio>
            <audio id="a2" controls style="width:400px;height:80px"></audio>
            <video id="v" controls width="240" height="120" src="clip.mp4"></video>
            "#,
        );
        assert_eq!(page.rect("a1")[2..], [300., 54.]);
        assert_eq!(page.rect("a2")[2..], [400., 80.]);

        let cmds = page.document.take_media_commands();
        let load = cmds.into_iter().next().expect("video load");
        page.document
            .media_update(
                &mut page.runtime,
                load.node,
                load.generation,
                verve_dom::MediaUpdate::Metadata {
                    duration: 10.,
                    width: 240,
                    height: 120,
                    seekable: true,
                },
            )
            .expect("metadata");
        page.document
            .media_update(
                &mut page.runtime,
                load.node,
                load.generation,
                verve_dom::MediaUpdate::FrameReady,
            )
            .expect("frame ready");
        // 发起静音播放与 seek，但故意不回执 Playing/Seeked，验证控制条展示的是请求态。
        page.runtime
            .eval(
                "const v = document.getElementById('v'); v.muted = true; v.play(); v.currentTime = 3;",
            )
            .expect("request play and seek");
        page.runtime.run_microtasks();
        let update = page.document.update();
        page.engine.update(&update.snapshot, &update.changes);
        let bar = page
            .engine
            .display_list()
            .items
            .iter()
            .find_map(|item| match item {
                PaintItem::Control(ctrl) if ctrl.node == load.node => match ctrl.kind {
                    verve_layout::ControlKind::MediaBar(bar) => Some(bar),
                    _ => None,
                },
                _ => None,
            })
            .expect("video media bar");
        assert!(!bar.paused, "bar should reflect pending play request");
        assert!(
            (bar.current_time - 3.).abs() < 1e-6,
            "bar should reflect pending seek"
        );
    });
}

#[test]
fn replaced_elements_and_controls_with_display_inline_keep_their_box() {
    on_page(|| {
        let page = page(&format!(
            r#"<p>a <img id="img" style="display:inline" width="30" height="20" src="{P40X20}"> b <video id="video" style="display:inline" width="40" height="20">fallback</video> c <canvas id="canvas" style="display:inline" width="50" height="20"></canvas> d <input id="input" style="display:inline;width:60px"> e <svg id="svg" style="display:inline" width="70" height="20"></svg> f</p>"#
        ));
        let line = page.rect("img");
        for (id, width) in [
            ("img", 30.),
            ("video", 40.),
            ("canvas", 50.),
            ("input", 60.),
            ("svg", 70.),
        ] {
            let rect = page.rect(id);
            assert!(
                rect[2] >= width && rect[3] > 0.,
                "{id} with display:inline is an atomic inline of its own size: {rect:?}"
            );
            // Inline, in the text's line: not a block of its own.
            assert!(
                rect[1] < line[1] + line[3] && line[1] < rect[1] + rect[3],
                "{id} is on the line the image is on: {rect:?} vs {line:?}"
            );
        }
        let has_fallback_text = page
            .items_of("video")
            .iter()
            .any(|item| matches!(item, PaintItem::Glyphs { .. }));
        assert!(!has_fallback_text, "a video's fallback is not painted");
    });
}

#[test]
fn percent_img_inside_auto_height_inline_flex_picture_keeps_aspect_ratio() {
    on_page(|| {
        let page = page(&format!(
            r#"<div style="width:200px">
                 <a id="a" style="display:block;width:100%;height:100%">
                   <picture id="pic" style="display:inline-flex;width:100%;height:100%">
                     <source srcset="{P40X20}">
                     <img id="img" style="display:block;width:100%;height:100%" src="{P40X20}">
                   </picture>
                 </a>
               </div>"#
        ));
        let img = page.rect("img");
        let pic = page.rect("pic");
        assert_eq!(
            img[2..],
            [200., 100.],
            "2:1 image resolves height from width"
        );
        assert_eq!(
            pic[2..],
            [200., 100.],
            "inline-flex picture hugs image height"
        );
    });
}

#[test]
fn inline_flex_child_with_flex_1_zero_percent_and_overflow_hidden_does_not_collapse() {
    on_page(|| {
        let page = page(
            r#"<div style="display:flex;width:240px">
                 <a id="owner" style="display:inline-flex;align-items:center">
                   <span id="author" style="flex:1 1 0%;display:-webkit-box;overflow:hidden;text-overflow:ellipsis;-webkit-line-clamp:1">AuthorName</span>
                   <span id="date" style="margin-left:4px">Date</span>
                 </a>
               </div>"#,
        );
        let author = page.rect("author");
        assert!(
            author[2] >= 40.,
            "0% flex-basis in indefinite inline-flex must fall back to content width, got {author:?}"
        );
    });
}
