//! 4. 盒模型、背景、渐变与视觉特效探针。

use verve_layout::{Fill, PaintItem};

use super::{Category, Probe, Status, check_near, page};

pub const PROBES: &[Probe] = &[
    Probe {
        category: Category::BoxVisual,
        id: "box.sizing.border_box_aspect_ratio",
        name: "box-sizing: border-box 与 aspect-ratio",
        expected: Status::Supported,
        gap: "",
        run: probe_border_box_aspect,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.gradients_shadow_opacity",
        name: "linear/radial/conic 渐变、多重 box-shadow 与 opacity 组",
        expected: Status::Supported,
        gap: "",
        run: probe_gradients_shadow_opacity,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.mask_image",
        name: "CSS mask-image / PushMask 遮罩原语",
        expected: Status::Supported,
        gap: "",
        run: probe_mask_image,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.clip_path_inset",
        name: "clip-path: inset(... round ...) 矩形圆角裁切",
        expected: Status::Supported,
        gap: "",
        run: probe_clip_path_inset,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.clip_path_polygon",
        name: "clip-path: polygon() / circle() 几何裁切",
        expected: Status::Supported,
        gap: "",
        run: probe_clip_path_polygon,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.filter_blur_paint",
        name: "filter: blur() 视觉滤镜绘制原语",
        expected: Status::Supported,
        gap: "",
        run: probe_filter_paint,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.backdrop_filter_paint",
        name: "backdrop-filter: blur() 背景滤镜绘制",
        expected: Status::Supported,
        gap: "",
        run: probe_backdrop_filter_paint,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.mix_blend_mode_paint",
        name: "mix-blend-mode 混合模式绘制原语",
        expected: Status::Supported,
        gap: "",
        run: probe_mix_blend_mode_paint,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.border_radius_elliptical",
        name: "border-radius 椭圆角 (x / y 语法)",
        expected: Status::Supported,
        gap: "",
        run: probe_elliptical_radius,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.background_clip_text",
        name: "background-clip: text 渐变文字裁切",
        expected: Status::Supported,
        gap: "",
        run: probe_bg_clip_text,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.border_image",
        name: "border-image 图像边框",
        expected: Status::Supported,
        gap: "",
        run: probe_border_image,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.rounded_overflow_clip",
        name: "圆角 overflow: hidden 裁切传播",
        expected: Status::Supported,
        gap: "",
        run: probe_rounded_overflow_clip,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.opacity_group_isolation",
        name: "组级 opacity 孤立合成作用域",
        expected: Status::Supported,
        gap: "",
        run: probe_opacity_group_isolation,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.background_blend_mode",
        name: "background-blend-mode 盒内多背景混合",
        expected: Status::Supported,
        gap: "",
        run: probe_background_blend_mode,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.background_attachment_fixed",
        name: "background-attachment: fixed 视口固定背景",
        expected: Status::Supported,
        gap: "",
        run: probe_background_attachment_fixed,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.image_set_dpr",
        name: "image-set() 按 DPR 选源",
        expected: Status::Supported,
        gap: "",
        run: probe_image_set_dpr,
    },
];

fn probe_border_box_aspect() -> Result<(), String> {
    let laid = page(
        r#"
        #a { box-sizing: border-box; width: 200px; padding: 20px; border: 5px solid black; aspect-ratio: 2 / 1; }
        "#,
        r#"<div id="a"></div>"#,
    );
    check_near("border-box width", laid.rect("a")[2], 200.0)?;
    check_near("aspect-ratio height", laid.rect("a")[3], 100.0)
}

fn probe_gradients_shadow_opacity() -> Result<(), String> {
    let laid = page(
        r#"
        #a {
            width: 100px; height: 100px; opacity: 0.5;
            background: linear-gradient(90deg, red, blue);
            box-shadow: 2px 2px 4px black, inset 0 0 2px white;
        }
        #b { width: 100px; height: 100px; background: radial-gradient(circle, red, blue); }
        #c { width: 100px; height: 100px; background: conic-gradient(red, blue); }
        "#,
        r#"<div id="a"></div><div id="b"></div><div id="c"></div>"#,
    );
    let list = laid.list();
    let has_opacity = list
        .items
        .iter()
        .any(|i| matches!(i, PaintItem::PushOpacity { opacity: o, .. } if (*o - 0.5).abs() < 0.01));
    if !has_opacity {
        return Err("缺少 PushOpacity(0.5)".into());
    }
    let a_box = laid.items_of("a").into_iter().find_map(|i| match i {
        PaintItem::Box(b) => Some((b.fills_vec(), b.shadows().to_vec())),
        _ => None,
    });
    let Some((bg, shadows)) = a_box else {
        return Err("缺少 #a PaintItem::Box".into());
    };
    if !bg.iter().any(|f| matches!(f, Fill::Linear { .. })) {
        return Err("缺少 Fill::Linear 渐变".into());
    }
    if shadows.len() != 2 {
        return Err(format!("期望 2 层 box-shadow，实测 {}", shadows.len()));
    }
    if list.rasters.len() < 2 {
        return Err(format!(
            "radial/conic 渐变应生成 >=2 个 RasterSpec，实测 {}",
            list.rasters.len()
        ));
    }
    Ok(())
}

fn probe_mask_image() -> Result<(), String> {
    let laid = page(
        r#"
        #m { width: 80px; height: 80px; background: red; mask-image: linear-gradient(black, transparent); }
        "#,
        r#"<div id="m"></div>"#,
    );
    if laid
        .list()
        .items
        .iter()
        .any(|i| matches!(i, PaintItem::PushMask(_)))
    {
        Ok(())
    } else {
        Err("DisplayList 中未生成 PushMask".into())
    }
}

fn probe_clip_path_inset() -> Result<(), String> {
    let laid = page(
        r#"
        #t { width: 100px; height: 100px; background: red; clip-path: inset(10px 20px round 8px); }
        "#,
        r#"<div id="t"></div>"#,
    );
    let clipped = laid.list().items.iter().any(|item| match item {
        PaintItem::PushClip { bounds, radii } => {
            (bounds.width - 60.0).abs() < 0.5
                && (bounds.height - 80.0).abs() < 0.5
                && (radii[0] - 8.0).abs() < 0.5
        }
        _ => false,
    });
    if clipped {
        Ok(())
    } else {
        Err("clip-path: inset 未生成 60×80 (r=8) PushClip".into())
    }
}

fn probe_clip_path_polygon() -> Result<(), String> {
    let laid = page(
        r#"
        #t { width: 100px; height: 100px; background: red; clip-path: polygon(0 0, 100% 0, 50% 100%); }
        "#,
        r#"<div id="t"></div>"#,
    );
    let has_clip_or_mask = laid
        .list()
        .items
        .iter()
        .any(|item| matches!(item, PaintItem::PushClip { .. } | PaintItem::PushMask(_)));
    if has_clip_or_mask {
        Ok(())
    } else {
        Err("clip-path: polygon() 未生成任何裁切/遮罩绘制项".into())
    }
}

fn probe_filter_paint() -> Result<(), String> {
    let plain = page(
        r#"#t { width: 60px; height: 60px; background: red; }"#,
        r#"<div id="t"></div>"#,
    );
    let filtered = page(
        r#"#t { width: 60px; height: 60px; background: red; filter: blur(6px); }"#,
        r#"<div id="t"></div>"#,
    );
    if plain.list().items == filtered.list().items {
        Err("filter: blur(6px) 产出的 DisplayList 与无滤镜完全相同".into())
    } else {
        Ok(())
    }
}

fn probe_backdrop_filter_paint() -> Result<(), String> {
    let plain = page(
        r#"#t { width: 60px; height: 60px; background: rgba(0,0,0,0.2); }"#,
        r#"<div id="t"></div>"#,
    );
    let filtered = page(
        r#"#t { width: 60px; height: 60px; background: rgba(0,0,0,0.2); backdrop-filter: blur(8px); }"#,
        r#"<div id="t"></div>"#,
    );
    if plain.list().items == filtered.list().items {
        Err("backdrop-filter: blur(8px) 未产生独立绘制原语".into())
    } else {
        Ok(())
    }
}

fn probe_mix_blend_mode_paint() -> Result<(), String> {
    let plain = page(
        r#"#t { width: 60px; height: 60px; background: red; }"#,
        r#"<div id="t"></div>"#,
    );
    let blended = page(
        r#"#t { width: 60px; height: 60px; background: red; mix-blend-mode: multiply; }"#,
        r#"<div id="t"></div>"#,
    );
    if plain.list().items == blended.list().items {
        Err("mix-blend-mode: multiply 未产生混合绘制原语".into())
    } else {
        Ok(())
    }
}

fn probe_elliptical_radius() -> Result<(), String> {
    let a = page(
        r#"#t { width: 100px; height: 100px; background: red; border-radius: 40px / 10px; }"#,
        r#"<div id="t"></div>"#,
    );
    let b = page(
        r#"#t { width: 100px; height: 100px; background: red; border-radius: 40px; }"#,
        r#"<div id="t"></div>"#,
    );
    if a.list().items == b.list().items {
        Err("border-radius: 40px / 10px 与正圆角 40px 输出完全一致（丢失垂直半径）".into())
    } else {
        Ok(())
    }
}

fn probe_bg_clip_text() -> Result<(), String> {
    let a = page(
        r#"#t { background: linear-gradient(red, blue); background-clip: text; color: transparent; }"#,
        r#"<div id="t">Hello</div>"#,
    );
    let b = page(
        r#"#t { background: linear-gradient(red, blue); color: transparent; }"#,
        r#"<div id="t">Hello</div>"#,
    );
    if a.list().items == b.list().items {
        return Err("background-clip: text 未改变绘制输出".into());
    }
    let has_placed_clip = a
        .list()
        .placed(&|_| None)
        .iter()
        .any(|p| matches!(p.item, PaintItem::Glyphs { .. }) && p.text_clip.is_some());
    if !has_placed_clip {
        return Err("DisplayList::placed 未将 PushTextClip 传播至文字项".into());
    }
    Ok(())
}

fn probe_border_image() -> Result<(), String> {
    let a = page(
        r#"#t { width: 80px; height: 80px; border: 10px solid transparent; border-image: linear-gradient(red, blue) 10; }"#,
        r#"<div id="t"></div>"#,
    );
    let b = page(
        r#"#t { width: 80px; height: 80px; border: 10px solid transparent; }"#,
        r#"<div id="t"></div>"#,
    );
    if a.list().items == b.list().items {
        Err("border-image 未产生边框绘制输出".into())
    } else {
        Ok(())
    }
}

fn probe_rounded_overflow_clip() -> Result<(), String> {
    let laid = page(
        r#"
        #wrap { width: 80px; height: 80px; border-radius: 20px; overflow: hidden; }
        #inner { width: 80px; height: 80px; background: red; }
        "#,
        r#"<div id="wrap"><div id="inner"></div></div>"#,
    );
    let has_rounded_clip = laid
        .list()
        .placed(&|_| None)
        .iter()
        .any(|p| p.rounded_clip.is_some_and(|(_, r)| r[0] >= 19.5));
    if has_rounded_clip {
        Ok(())
    } else {
        Err("overflow: hidden + border-radius 未传播 rounded_clip 到子元素".into())
    }
}

fn probe_opacity_group_isolation() -> Result<(), String> {
    let laid = page(
        r#"
        #g { opacity: 0.5; width: 80px; height: 80px; }
        #a { width: 40px; height: 40px; background: red; }
        #b { width: 40px; height: 40px; background: blue; margin-top: -20px; }
        "#,
        r#"<div id="g"><div id="a"></div><div id="b"></div></div>"#,
    );
    let grouped = laid
        .list()
        .placed(&|_| None)
        .iter()
        .filter(|p| p.opacity_group.is_some_and(|(_, a)| (a - 0.5).abs() < 0.01))
        .count();
    if grouped >= 2 {
        Ok(())
    } else {
        Err(format!(
            "期望 >=2 个子绘制项带 opacity_group，实测 {grouped}"
        ))
    }
}

fn probe_background_blend_mode() -> Result<(), String> {
    let laid = page(
        r#"
        #t {
            width: 80px; height: 80px;
            background-color: red;
            background-image: linear-gradient(green, blue);
            background-blend-mode: multiply;
        }
        "#,
        r#"<div id="t"></div>"#,
    );
    let has_blend = laid.items_of("t").into_iter().any(|item| match item {
        PaintItem::Box(b) => b
            .background_blend()
            .contains(&verve_layout::BlendMode::Multiply),
        _ => false,
    });
    if has_blend {
        Ok(())
    } else {
        Err("background-blend-mode: multiply 未写入 BoxItem::background_blend".into())
    }
}

fn probe_background_attachment_fixed() -> Result<(), String> {
    // 1x1 透明 PNG data URL
    let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let css = format!(
        r#"#t {{ width: 80px; height: 80px; background-image: url("{png}"); background-attachment: fixed; }}"#
    );
    let laid = page(&css, r#"<div id="t"></div>"#);
    let has_fixed = laid.items_of("t").into_iter().any(|item| match item {
        PaintItem::Box(b) => b
            .extra_fills()
            .iter()
            .any(|fill| matches!(fill, Fill::Picture { fixed: true, .. })),
        _ => false,
    });
    if has_fixed {
        Ok(())
    } else {
        Err("background-attachment: fixed 未生成 Fill::Picture { fixed: true }".into())
    }
}

fn probe_image_set_dpr() -> Result<(), String> {
    use verve_dom::canvas::sources::url_of_layer_for;
    let decl = r#"image-set(url("1x.png") 1x, url("2x.png") 2x)"#;
    if url_of_layer_for(decl, 1.).as_deref() != Some("1x.png") {
        return Err("image-set() 在 DPR=1 时未选中 1x.png".into());
    }
    if url_of_layer_for(decl, 2.).as_deref() != Some("2x.png") {
        return Err("image-set() 在 DPR=2 时未选中 2x.png".into());
    }
    Ok(())
}
