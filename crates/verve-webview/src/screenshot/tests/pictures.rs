use super::*;

#[test]
fn opaque_picture_matches_skia_at_device_pixel_edges() {
    let key = ImageKey(44);
    let bytes = [
        0, 128, 255, 255, 254, 1, 2, 255, 3, 4, 5, 255, 67, 89, 45, 255, 9, 7, 5, 255, 255, 0, 0,
        255,
    ];
    let images = table_of(key, 3, &bytes);
    let list = list(vec![]);
    let videos = VideoFrameTable::default();
    // 含非零局部原点和 2 倍 DPR，第二例恰好触及画布右下角。
    for (x, y, background) in [(0., 0., Color::TRANSPARENT), (5., 6., Color::WHITE)] {
        let bounds = Rect::new((256. + x) / 2., (128. + y) / 2., 1.5, 1.);
        let commands = masked::moved_all(
            &[Command {
                clip: Some(Rect::new(128., 64., 4., 4.)),
                shape: Shape::Picture {
                    bounds,
                    visible: bounds,
                    radii: [0.; 4],
                    image: key,
                    frame: 0,
                    alpha: 1.,
                },
            }],
            (256, 128),
            2.,
        );
        let mut canvas = Pixmap::new(8, 8).unwrap();
        canvas.fill(background);
        let mut actual = Painter::over(canvas.clone(), &list, &images, &videos);
        actual.run(&commands);
        assert!(actual.pages.is_empty());
        assert_eq!(
            pixel(&actual.picture, x as u32, y as u32),
            [255, 128, 0, 255]
        );
        let mut reference = Painter::over(canvas, &list, &images, &videos);
        let pixmap = reference.page_pixmap(key, 0).unwrap();
        let target = Rect::new(x, y, 3., 2.);
        reference.draw_pixmap(&pixmap, target, target, [0.; 4], 1., None);
        assert_eq!(actual.picture.data(), reference.picture.data());
    }
}

#[test]
fn opaque_picture_falls_back_before_writing_any_pixels() {
    let key = ImageKey(45);
    let list = list(vec![]);
    let videos = VideoFrameTable::default();
    let rect = Rect::new(2., 2., 2., 2.);
    let mut bytes = [20, 50, 200, 255].repeat(4);
    for case in [
        "alpha",
        "opacity",
        "clip",
        "crop",
        "radius",
        "blend",
        "transform",
        "fraction",
        "scale",
        "edge",
    ] {
        bytes[15] = if case == "alpha" { 128 } else { 255 };
        let images = table_of(key, 2, &bytes);
        let bounds = match case {
            "fraction" => Rect::new(2.25, 2., 2., 2.),
            "scale" => Rect::new(2., 2., 3., 2.),
            "edge" => Rect::new(-1., 2., 2., 2.),
            _ => rect,
        };
        let half = Rect::new(2., 2., 1., 2.);
        let visible = if case == "crop" { half } else { bounds };
        let radii = if case == "radius" { [1.; 4] } else { [0.; 4] };
        let alpha = if case == "opacity" { 0.5 } else { 1. };
        let clip = (case == "clip").then_some(half);
        let paint = || {
            let mut canvas = Pixmap::new(6, 6).unwrap();
            canvas.fill(Color::from_rgba8(12, 80, 130, 127));
            let mut painter = Painter::over(canvas, &list, &images, &videos);
            if case == "blend" {
                painter.blends.push(SkiaBlendMode::Multiply);
            }
            if case == "transform" {
                painter.transforms.push(Transform::from_translate(1., 0.));
            }
            painter
        };
        let mut actual = paint();
        if case == "alpha" {
            let before = actual.picture.clone();
            assert!(!actual.copy_opaque_picture(key, 0, bounds));
            assert_eq!(actual.picture.data(), before.data());
        }
        actual.draw(&Command {
            clip,
            shape: Shape::Picture {
                bounds,
                visible,
                radii,
                image: key,
                frame: 0,
                alpha,
            },
        });
        assert_eq!(actual.pages.len(), 1, "{case}");
        let mut reference = paint();
        let mask = clip.and_then(|clip| reference.mask_of(clip));
        let pixmap = reference.page_pixmap(key, 0).unwrap();
        reference.draw_pixmap(&pixmap, bounds, visible, radii, alpha, mask.as_deref());
        assert_eq!(actual.picture.data(), reference.picture.data(), "{case}");
    }
}

#[test]
fn disjoint_pictures_skip_bitmap_conversion_and_mask_allocation() {
    let key = ImageKey(42);
    let images = table_of(key, 1, &[7, 50, 210, 255]);
    let list = list(vec![]);
    let videos = VideoFrameTable::default();
    let mut painter = Painter::over(Pixmap::new(8, 8).unwrap(), &list, &images, &videos);
    for (x, y, tx, ty) in [
        (-12., 1., 0., 0.),
        (1., -12., 0., 0.),
        (10., 1., 0., 0.),
        (1., 10., 0., 0.),
        (1., 1., 10., 0.),
        (1., 1., 0., -12.),
    ] {
        let bounds = Rect::new(x, y, 6., 6.);
        painter.transforms.push(Transform::from_translate(tx, ty));
        painter.draw(&Command {
            clip: Some(Rect::new(0., 0., 7., 8.)),
            shape: Shape::Picture {
                bounds,
                visible: bounds,
                radii: [0.; 4],
                image: key,
                frame: 0,
                alpha: 1.,
            },
        });
        painter.transforms.pop();
        assert!(painter.pages.is_empty());
        assert!(painter.mask.is_none());
    }
}

#[test]
fn picture_culling_preserves_partial_clipped_and_transformed_pixels() {
    let key = ImageKey(43);
    let images = table_of(key, 2, &[7, 50, 210, 255, 170, 90, 0, 128]);
    let list = list(vec![]);
    let videos = VideoFrameTable::default();
    let paint = || Painter::over(Pixmap::new(8, 8).unwrap(), &list, &images, &videos);
    // 模拟局部绘制的设备原点和非整数 DPR。后两例的未变换矩形完全在画布外。
    for (x, xf) in [
        (202., Transform::identity()),
        (214., Transform::from_translate(-10.25, 0.25)),
        (214., Transform::from_scale(0.5, 1.)),
    ] {
        let bounds = Rect::new(x, 103., 8., 5.);
        let commands = masked::moved_all(
            &[Command {
                clip: Some(Rect::new(205., 104., 6., 3.)),
                shape: Shape::Picture {
                    bounds,
                    visible: bounds,
                    radii: [0.5; 4],
                    image: key,
                    frame: 0,
                    alpha: 0.75,
                },
            }],
            (256, 128),
            1.25,
        );
        let mut actual = paint();
        actual.transforms.push(xf);
        actual.run(&commands);
        let mut reference = paint();
        reference.transforms.push(xf);
        let command = &commands[0];
        let Shape::Picture {
            bounds,
            visible,
            radii,
            ..
        } = &command.shape
        else {
            unreachable!()
        };
        let mask = command.clip.and_then(|clip| reference.mask_of(clip));
        reference.page_picture(*bounds, *visible, *radii, (key, 0, 0.75), mask.as_deref());
        assert!(reference.picture.data().iter().any(|&b| b != 0));
        assert_eq!(actual.picture.data(), reference.picture.data());
    }
}

#[test]
fn a_picture_smaller_than_its_clip_leaves_the_rest_to_the_page() {
    // `object-fit: contain` of a 2:1 picture in a 40x10 box: it fills the middle only.
    let key = ImageKey(6);
    let table = table_of(key, 2, &[0, 0, 255, 255, 255, 0, 0, 255]);
    let page = list(vec![PaintItem::Image {
        node: 1,
        bounds: Rect::new(10., 0., 20., 10.),
        clip: Rect::new(0., 0., 40., 10.),
        image: key,
        fit: verve_layout::ObjectFit::Contain,
        frame: 0,
    }]);
    let picture = render_with(&page, &table, (40, 10), Some([1.; 4]), &|_| None).unwrap();
    assert_eq!(pixel(&picture, 5, 5), [255, 255, 255, 255]);
    assert_eq!(pixel(&picture, 12, 5), [255, 0, 0, 255]);
    assert_eq!(pixel(&picture, 28, 5), [0, 0, 255, 255]);
    assert_eq!(pixel(&picture, 35, 5), [255, 255, 255, 255]);
}

#[test]
fn transparent_gradient_to_white_matches_clear_white_on_white_and_blue() {
    let html = r#"<style>
        body { margin: 0 }
        div { position: relative; height: 17px; background: white }
        .blue { background: blue }
        div::before { content: ""; display: block; position: absolute; inset: 0;
                      background-image: linear-gradient(STOPS) }
    </style>
    <div></div><div class="blue"></div>"#;
    // 用相同坐标绘制三组渐变，避免不同平移量造成插值末位舍入差异。
    let draw = |stops| {
        layout_and_render_html(&html.replace("STOPS", stops), (64, 34), None, Some([1.; 4])).1
    };
    let reference = draw("rgba(255,255,255,0), #fff");
    for stops in ["rgba(0, 0, 0, 0), color(srgb 1 1 1)", "transparent, #fff"] {
        let pic = draw(stops);
        for y in 0..34 {
            assert_eq!(
                pixel(&pic, 20, y),
                pixel(&reference, 20, y),
                "{stops} at y={y}"
            );
        }
    }
    // 中心像素正好位于渐变中点。白底不能变灰，蓝底仍须透出一半。
    assert_eq!(pixel(&reference, 20, 8), [255; 4]);
    let [r, g, b, a] = pixel(&reference, 20, 25);
    assert!(r.abs_diff(128) <= 1 && g.abs_diff(128) <= 1 && b >= 254 && a == 255);
}

#[test]
fn image_radius_clips_the_cover_without_changing_shared_pixels() {
    const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAQAAAACCAYAAAB/qH1jAAAAEklEQVR4nGP4z8DwHxkzoAsAAA8hD/EEN8afAAAAAElFTkSuQmCC";
    let html = format!(
        r#"<style>body {{ margin:0 }} img {{ width:24px; height:24px;
               vertical-align:top; object-fit:cover }}</style>
           <img style="border-radius:50%" src="{PNG}"><img src="{PNG}">"#
    );
    let size = (48, 24);
    let (page, _) = layout_and_render_html(&html, size, None, None);
    let key = page
        .items
        .iter()
        .find_map(|item| match item {
            PaintItem::Image { image, .. } => Some(*image),
            _ => None,
        })
        .expect("image in display list");
    // 两个实例共用解码结果。第一张按内容盒裁出圆形，第二张仍保留四角。
    let table = table_of(key, 4, &[0, 0, 255, 255].repeat(8));
    let picture = render_with(&page, &table, size, Some([1.; 4]), &|_| None).unwrap();
    for (x, y) in [(1, 1), (22, 1), (1, 22), (22, 22)] {
        assert_eq!(pixel(&picture, x, y), [255; 4]);
        assert_eq!(pixel(&picture, x + 24, y), [255, 0, 0, 255]);
    }
    assert_eq!(pixel(&picture, 12, 12), [255, 0, 0, 255]);
}

#[test]
fn rounded_clip_masks_overflowing_child_corners() {
    let page = list(vec![
        PaintItem::PushClip {
            bounds: Rect::new(0., 0., 40., 40.),
            radii: [16.; 4],
        },
        simple_box(Rect::new(0., 0., 40., 40.), [1., 0., 0., 1.]),
        PaintItem::PopClip,
    ]);
    let picture = render(&page, (40, 40), None, &|_| None).expect("rounded clip render");
    assert_eq!(pixel(&picture, 1, 1)[3], 0);
    assert_eq!(pixel(&picture, 38, 1)[3], 0);
    assert_eq!(pixel(&picture, 1, 38)[3], 0);
    assert_eq!(pixel(&picture, 38, 38)[3], 0);
    assert_eq!(pixel(&picture, 20, 20), [255, 0, 0, 255]);
}
