//! 8. 变换、过渡与动画特性探针。

use super::{Category, Probe, Status, advance_frame, check_near, computed, page, page_with_script};

pub const PROBES: &[Probe] = &[
    Probe {
        category: Category::TransformAnim,
        id: "fx.transform.translate_calc_hit",
        name: "transform: translate()（含 % 与混合 calc()）坐标与命中测试",
        expected: Status::Supported,
        gap: "",
        run: probe_transform_translate,
    },
    Probe {
        category: Category::TransformAnim,
        id: "fx.transform.individual_translate",
        name: "独立变换属性 translate",
        expected: Status::Supported,
        gap: "",
        run: probe_individual_translate,
    },
    Probe {
        category: Category::TransformAnim,
        id: "fx.animation.keyframes_easing",
        name: "@keyframes 动画与 cubic-bezier / steps / linear() 缓动插值",
        expected: Status::Supported,
        gap: "",
        run: probe_keyframes_animation,
    },
    Probe {
        category: Category::TransformAnim,
        id: "fx.transition.midframe",
        name: "CSS transition 属性变更中间帧插值",
        expected: Status::Supported,
        gap: "",
        run: probe_css_transition,
    },
    Probe {
        category: Category::TransformAnim,
        id: "fx.transform.scale_geometry",
        name: "transform: scale() 渲染缩放（含视觉边界变化）",
        expected: Status::Partial,
        gap: "verve-layout/transform.rs 仅执行 2D 平移，忽略 scale/rotate/skew 线性分量",
        run: probe_transform_scale,
    },
    Probe {
        category: Category::TransformAnim,
        id: "fx.transform.rotate_paint",
        name: "transform: rotate() 旋转绘制原语",
        expected: Status::Partial,
        gap: "transform: rotate() 仅标 lossy=true，未写入 DisplayList 或旋转绘制",
        run: probe_transform_rotate,
    },
    Probe {
        category: Category::TransformAnim,
        id: "fx.animation.mixed_unit_interp",
        name: "跨单位动画插值 (width: 0px -> 50%)",
        expected: Status::Partial,
        gap: "interpolate.rs 要求起止单位一致，跨单位插值退化为 50% 离散跳变",
        run: probe_mixed_unit_interp,
    },
    Probe {
        category: Category::TransformAnim,
        id: "fx.transition.allow_discrete",
        name: "transition-behavior: allow-discrete 离散属性过渡",
        expected: Status::Unsupported,
        gap: "未实现 CSS Transitions 2 allow-discrete 与 @starting-style",
        run: probe_allow_discrete,
    },
    Probe {
        category: Category::TransformAnim,
        id: "fx.animation.scroll_timeline",
        name: "Scroll-driven Animations (animation-timeline: scroll())",
        expected: Status::Unsupported,
        gap: "未实现滚动驱动时间轴 animation-timeline / scroll() / view()",
        run: probe_scroll_timeline,
    },
];

fn probe_transform_translate() -> Result<(), String> {
    let laid = page(
        r#"
        #t { width: 100px; height: 40px; transform: translate(calc(50% + 10px), 25px); }
        "#,
        r#"<div id="t"></div>"#,
    );
    // 50% of 100 = 50, +10 = 60
    check_near("translated x", laid.rect("t")[0], 60.0)?;
    check_near("translated y", laid.rect("t")[1], 25.0)?;
    let hit = laid.engine.hit_test(70.0, 35.0).map(|n| laid.name(n));
    if hit.as_deref() != Some("t") {
        return Err(format!("translated hit got {hit:?}, want Some(\"t\")"));
    }
    Ok(())
}

fn probe_individual_translate() -> Result<(), String> {
    let laid = page(
        r#"#t { width: 100px; height: 40px; translate: 35px 15px; }"#,
        r#"<div id="t"></div>"#,
    );
    check_near("translate x", laid.rect("t")[0], 35.0)?;
    check_near("translate y", laid.rect("t")[1], 15.0)
}

fn probe_keyframes_animation() -> Result<(), String> {
    let mut laid = page(
        r#"
        @keyframes grow { from { width: 100px; } to { width: 300px; } }
        #t { height: 20px; animation: grow 1000ms linear forwards; }
        "#,
        r#"<div id="t"></div>"#,
    );
    advance_frame(&mut laid, 0.0);
    advance_frame(&mut laid, 500.0);
    check_near("mid-animation width at 500ms", laid.rect("t")[2], 200.0)
}

fn probe_css_transition() -> Result<(), String> {
    let mut laid = page(
        r#"
        #t { width: 100px; height: 20px; transition: width 1000ms linear; }
        #t.wide { width: 300px; }
        "#,
        r#"<div id="t"></div>"#,
    );
    advance_frame(&mut laid, 0.0);
    laid.runtime
        .eval("document.getElementById('t').classList.add('wide');")
        .map_err(|e| format!("eval: {e}"))?;
    advance_frame(&mut laid, 0.0);
    advance_frame(&mut laid, 500.0);
    check_near("mid-transition width at 500ms", laid.rect("t")[2], 200.0)
}

fn probe_transform_scale() -> Result<(), String> {
    let laid = page(
        r#"#t { width: 100px; height: 40px; transform: scale(2); transform-origin: 0 0; }"#,
        r#"<div id="t"></div>"#,
    );
    // 放大 2 倍后渲染视觉宽应为 200px
    check_near("scaled visual width", laid.rect("t")[2], 200.0)
}

fn probe_transform_rotate() -> Result<(), String> {
    let plain = page(
        r#"#t { width: 100px; height: 40px; background: red; }"#,
        r#"<div id="t"></div>"#,
    );
    let rotated = page(
        r#"#t { width: 100px; height: 40px; background: red; transform: rotate(45deg); }"#,
        r#"<div id="t"></div>"#,
    );
    if *plain.list().items == *rotated.list().items {
        Err("transform: rotate(45deg) 产出的 DisplayList 与未旋转完全相同".into())
    } else {
        Ok(())
    }
}

fn probe_mixed_unit_interp() -> Result<(), String> {
    let mut laid = page(
        r#"
        @keyframes mix { from { width: 0px; } to { width: 50%; } }
        #p { width: 400px; }
        #t { height: 20px; animation: mix 1000ms linear forwards; }
        "#,
        r#"<div id="p"><div id="t"></div></div>"#,
    );
    advance_frame(&mut laid, 0.0);
    advance_frame(&mut laid, 250.0);
    // 25% 进度时应为 12.5% = 50px（若退化离散插值则停在 0px）
    check_near("mixed unit interp at 25%", laid.rect("t")[2], 50.0)
}

fn probe_allow_discrete() -> Result<(), String> {
    let mut laid = page(
        r#"
        #t { display: block; width: 100px; height: 20px; transition: display 1000ms allow-discrete; }
        #t.gone { display: none; }
        "#,
        r#"<div id="t"></div>"#,
    );
    advance_frame(&mut laid, 0.0);
    laid.runtime
        .eval("document.getElementById('t').classList.add('gone');")
        .map_err(|e| format!("eval: {e}"))?;
    advance_frame(&mut laid, 0.0);
    advance_frame(&mut laid, 500.0);
    // allow-discrete 从 block -> none 时在 0..100% 期间应保持 display: block
    let disp = computed(&mut laid, "t", "display")?;
    if disp != "block" {
        return Err(format!(
            "allow-discrete 50% display got {disp:?}, want \"block\""
        ));
    }
    Ok(())
}

fn probe_scroll_timeline() -> Result<(), String> {
    let mut laid = page_with_script(
        r#"
        @keyframes move { from { width: 100px; } to { width: 300px; } }
        #sc { width: 400px; height: 100px; overflow: auto; }
        #t { height: 20px; animation: move linear; animation-timeline: scroll(nearest); }
        #tail { height: 300px; }
        "#,
        r#"<div id="sc"><div id="t"></div><div id="tail"></div></div>"#,
        "",
    );
    laid.scroll_to("sc", 0.0, 110.0);
    advance_frame(&mut laid, 16.0);
    // 滚动到中点时宽度应明显大于起始 100px
    let w = laid.rect("t")[2];
    if (w - 200.0).abs() > 25.0 {
        return Err(format!("scroll-timeline mid width got {w:.1}, want ~200"));
    }
    Ok(())
}
