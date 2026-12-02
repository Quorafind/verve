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
        expected: Status::Partial,
        gap: "paint_style.rs 仅实现 clip-path: inset()，未支持 polygon/circle/ellipse/path",
        run: probe_clip_path_polygon,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.filter_blur_paint",
        name: "filter: blur() 视觉滤镜绘制原语",
        expected: Status::Partial,
        gap: "filter 仅触发层叠上下文与 fixed 包含块，DisplayList 无滤镜渲染原语",
        run: probe_filter_paint,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.backdrop_filter_paint",
        name: "backdrop-filter: blur() 背景滤镜绘制",
        expected: Status::Partial,
        gap: "backdrop-filter 未接入 DisplayList 绘制管线",
        run: probe_backdrop_filter_paint,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.mix_blend_mode_paint",
        name: "mix-blend-mode 混合模式绘制原语",
        expected: Status::Partial,
        gap: "mix-blend-mode 仅触发层叠上下文，无混合模式绘制原语",
        run: probe_mix_blend_mode_paint,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.border_radius_elliptical",
        name: "border-radius 椭圆角 (x / y 语法)",
        expected: Status::Partial,
        gap: "shorthand.rs 丢弃 / 后垂直半径且 PaintItem::Box 仅存单标量半径",
        run: probe_elliptical_radius,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.background_clip_text",
        name: "background-clip: text 渐变文字裁切",
        expected: Status::Unsupported,
        gap: "background.rs 未支持 background-clip: text",
        run: probe_bg_clip_text,
    },
    Probe {
        category: Category::BoxVisual,
        id: "box.visual.border_image",
        name: "border-image 图像边框",
        expected: Status::Unsupported,
        gap: "未实现 border-image 解析与九宫格绘制",
        run: probe_border_image,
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
        .any(|i| matches!(i, PaintItem::PushOpacity(o) if (*o - 0.5).abs() < 0.01));
    if !has_opacity {
        return Err("缺少 PushOpacity(0.5)".into());
    }
    let a_box = laid.items_of("a").into_iter().find_map(|i| match i {
        PaintItem::Box {
            background,
            shadows,
            ..
        } => Some((background, shadows)),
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
    if *plain.list().items == *filtered.list().items {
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
    if *plain.list().items == *filtered.list().items {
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
    if *plain.list().items == *blended.list().items {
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
    if *a.list().items == *b.list().items {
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
    if *a.list().items == *b.list().items {
        Err("background-clip: text 未改变绘制输出".into())
    } else {
        Ok(())
    }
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
    if *a.list().items == *b.list().items {
        Err("border-image 未产生边框绘制输出".into())
    } else {
        Ok(())
    }
}
