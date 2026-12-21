//! 3. 值、单位与函数特性探针。

use verve_layout::{Fill, PaintItem};

use super::{Category, Probe, Status, check_near, computed, page};

pub const PROBES: &[Probe] = &[
    Probe {
        category: Category::Values,
        id: "val.math.calc_min_max_clamp_px",
        name: "纯长度 calc() / min() / max() / clamp()",
        expected: Status::Supported,
        gap: "",
        run: probe_math_px,
    },
    Probe {
        category: Category::Values,
        id: "val.units.rem_vw_vh_dvh",
        name: "相对与动态视口单位 (rem / vw / vh / dvh)",
        expected: Status::Supported,
        gap: "",
        run: probe_viewport_units,
    },
    Probe {
        category: Category::Values,
        id: "val.color.oklch_and_color_mix",
        name: "现代色彩空间 oklch() 与 color-mix()",
        expected: Status::Supported,
        gap: "",
        run: probe_modern_colors,
    },
    Probe {
        category: Category::Values,
        id: "val.logical.inline_block_rtl",
        name: "逻辑属性 margin-inline / inset-block 与 RTL 镜像",
        expected: Status::Supported,
        gap: "",
        run: probe_logical_props,
    },
    Probe {
        category: Category::Values,
        id: "val.math.calc_mixed_px_percent_layout",
        name: "混合 px + % 的 calc(50% - 20px) 盒模型布局",
        expected: Status::Supported,
        gap: "",
        run: probe_calc_mixed_layout,
    },
    Probe {
        category: Category::Values,
        id: "val.math.min_percent_px_layout",
        name: "含百分比的 min(50%, 200px) / clamp() 布局",
        expected: Status::Supported,
        gap: "",
        run: probe_min_percent_px,
    },
    Probe {
        category: Category::Values,
        id: "val.sizing.intrinsic_keywords",
        name: "固有尺寸关键字 width: fit-content / min-content / max-content",
        expected: Status::Supported,
        gap: "",
        run: probe_intrinsic_width,
    },
    Probe {
        category: Category::Values,
        id: "val.color.relative_calc",
        name: "相对颜色语法中的 calc() 通道运算 rgb(from ... calc(r * 0.5))",
        expected: Status::Supported,
        gap: "",
        run: probe_relative_color_calc,
    },
    Probe {
        category: Category::Values,
        id: "val.color.light_dark",
        name: "light-dark() 颜色函数",
        expected: Status::Supported,
        gap: "",
        run: probe_light_dark,
    },
    Probe {
        category: Category::Values,
        id: "val.units.lh_rlh",
        name: "行高单位 lh / rlh",
        expected: Status::Supported,
        gap: "",
        run: probe_lh_unit,
    },
    Probe {
        category: Category::Values,
        id: "val.math.trig_sin_cos",
        name: "CSS 三角函数 sin() / cos()",
        expected: Status::Supported,
        gap: "",
        run: probe_trig_math,
    },
    Probe {
        category: Category::Values,
        id: "val.units.container_query",
        name: "容器查询长度单位 cqw / cqh / cqi / cqb / cqmin / cqmax",
        expected: Status::Supported,
        gap: "",
        run: probe_container_units,
    },
    Probe {
        category: Category::Values,
        id: "val.math.exp_and_round_strategy",
        name: "CSS Values 4 指数数学函数 (pow/sqrt/hypot/log/exp) 与 round(策略)",
        expected: Status::Supported,
        gap: "",
        run: probe_exp_and_round,
    },
    Probe {
        category: Category::Values,
        id: "val.units.font_and_logical_viewport",
        name: "字体与逻辑视口单位 cap / ic / vi / vb",
        expected: Status::Supported,
        gap: "",
        run: probe_font_logical_units,
    },
];

fn probe_math_px() -> Result<(), String> {
    let laid = page(
        r#"
        #a { width: calc(100px + 2 * 25px); height: clamp(20px, 45px, 60px); }
        #b { width: min(300px, max(120px, 80px)); height: 20px; }
        "#,
        r#"<div id="a"></div><div id="b"></div>"#,
    );
    check_near("a.w", laid.rect("a")[2], 150.0)?;
    check_near("a.h", laid.rect("a")[3], 45.0)?;
    check_near("b.w", laid.rect("b")[2], 120.0)
}

fn probe_viewport_units() -> Result<(), String> {
    let laid = page(
        r#"
        html { font-size: 20px; }
        #a { width: 5rem; height: 10dvh; }
        #b { width: 25vw; height: 20vh; }
        "#,
        r#"<div id="a"></div><div id="b"></div>"#,
    );
    check_near("a.w (5rem)", laid.rect("a")[2], 100.0)?;
    check_near("a.h (10dvh of 600)", laid.rect("a")[3], 60.0)?;
    check_near("b.w (25vw of 800)", laid.rect("b")[2], 200.0)?;
    check_near("b.h (20vh of 600)", laid.rect("b")[3], 120.0)
}

fn probe_modern_colors() -> Result<(), String> {
    let laid = page(
        r#"
        #a { width: 40px; height: 40px; background: color-mix(in srgb, red 50%, blue 50%); }
        #b { width: 40px; height: 40px; background: oklch(0.6279 0.2577 29.23); }
        "#,
        r#"<div id="a"></div><div id="b"></div>"#,
    );
    let bg_of = |id: &str| {
        laid.items_of(id).into_iter().find_map(|item| match item {
            PaintItem::Box(b) => b.fills_vec().into_iter().find_map(|f| match f {
                Fill::Color(c) => Some(c),
                _ => None,
            }),
            _ => None,
        })
    };
    let a = bg_of("a").ok_or("missing color-mix fill")?;
    let b = bg_of("b").ok_or("missing oklch fill")?;
    if (a[0] - 0.5).abs() > 0.05 || (a[2] - 0.5).abs() > 0.05 {
        return Err(format!("color-mix rgb={a:?}"));
    }
    if b[0] < 0.85 || b[1] > 0.25 {
        return Err(format!("oklch red rgb={b:?}"));
    }
    Ok(())
}

fn probe_logical_props() -> Result<(), String> {
    let mut laid = page(
        r#"
        #box { direction: rtl; width: 200px; position: relative; height: 60px; }
        #c { position: absolute; inline-size: 60px; block-size: 30px; inset-inline-start: 25px; margin-inline-start: 10px; }
        "#,
        r#"<div id="box"><div id="c"></div></div>"#,
    );
    // RTL 下 inset-inline-start = right = 25px，margin-inline-start = margin-right = 10px
    // x = 200 - 25 - 10 - 60 = 105
    let mr = computed(&mut laid, "c", "margin-right")?;
    if mr != "10px" {
        return Err(format!(
            "rtl margin-inline-start -> margin-right got {mr:?}, want \"10px\""
        ));
    }
    check_near("rtl inset-inline-start x", laid.rect("c")[0], 105.0)?;
    check_near("inline-size", laid.rect("c")[2], 60.0)?;
    check_near("block-size", laid.rect("c")[3], 30.0)
}

fn probe_calc_mixed_layout() -> Result<(), String> {
    let laid = page(
        r#"
        #p { width: 400px; }
        #c { width: calc(50% - 20px); height: 20px; }
        "#,
        r#"<div id="p"><div id="c"></div></div>"#,
    );
    check_near("calc(50% - 20px) of 400", laid.rect("c")[2], 180.0)
}

fn probe_min_percent_px() -> Result<(), String> {
    let laid = page(
        r#"
        #p { width: 500px; }
        #c { width: min(50%, 180px); height: 20px; }
        "#,
        r#"<div id="p"><div id="c"></div></div>"#,
    );
    check_near("min(50%, 180px) of 500", laid.rect("c")[2], 180.0)
}

fn probe_intrinsic_width() -> Result<(), String> {
    let laid = page(
        r#"
        #t { width: fit-content; font-size: 16px; }
        "#,
        r#"<div id="t">ABCD</div>"#,
    );
    // HeadlessMeasurer: 4 chars * 8px = 32px，绝非父宽 800px
    check_near("fit-content width", laid.rect("t")[2], 32.0)
}

fn probe_relative_color_calc() -> Result<(), String> {
    let laid = page(
        r#"
        #t { width: 20px; height: 20px; background: rgb(from rgb(200, 100, 50) calc(r * 0.5) g b); }
        "#,
        r#"<div id="t"></div>"#,
    );
    let fill = laid.items_of("t").into_iter().find_map(|item| match item {
        PaintItem::Box(b) => b.fills_vec().into_iter().find_map(|f| match f {
            Fill::Color(c) => Some(c),
            _ => None,
        }),
        _ => None,
    });
    let Some(c) = fill else {
        return Err("background 未解析出颜色".into());
    };
    let r = c[0] * 255.0;
    if (r - 100.0).abs() > 3.0 {
        return Err(format!("got red={r:.1}, want 100"));
    }
    Ok(())
}

fn probe_light_dark() -> Result<(), String> {
    let laid = page(
        r#"
        #t { width: 20px; height: 20px; background: light-dark(rgb(0, 128, 0), rgb(255, 0, 0)); }
        "#,
        r#"<div id="t"></div>"#,
    );
    let has_green = laid.items_of("t").into_iter().any(|item| match item {
        PaintItem::Box(b) => b.fills_vec().iter().any(|f| match f {
            Fill::Color(c) => c[1] > 0.4 && c[0] < 0.1,
            _ => false,
        }),
        _ => false,
    });
    if has_green {
        Ok(())
    } else {
        Err("light-dark() 未产出绿色填充".into())
    }
}

fn probe_lh_unit() -> Result<(), String> {
    let mut laid = page(
        r#"
        #t { font-size: 16px; line-height: 24px; width: 2lh; height: 1lh; }
        "#,
        r#"<div id="t"></div>"#,
    );
    let _ = computed(&mut laid, "t", "width")?;
    check_near("2lh width", laid.rect("t")[2], 48.0)?;
    check_near("1lh height", laid.rect("t")[3], 24.0)
}

fn probe_trig_math() -> Result<(), String> {
    let laid = page(
        r#"
        #t { width: calc(100px * sin(90deg)); height: 20px; }
        "#,
        r#"<div id="t"></div>"#,
    );
    check_near("100px * sin(90deg)", laid.rect("t")[2], 100.0)
}

fn probe_container_units() -> Result<(), String> {
    let laid = page(
        r#"
        #box { container-type: size; width: 400px; height: 200px; }
        #a { width: 50cqw; height: 25cqh; }
        #b { width: 10cqmin; height: 10cqmax; }
        "#,
        r#"<div id="box"><div id="a"></div><div id="b"></div></div>"#,
    );
    check_near("50cqw of 400", laid.rect("a")[2], 200.0)?;
    check_near("25cqh of 200", laid.rect("a")[3], 50.0)?;
    check_near("10cqmin of (400,200)", laid.rect("b")[2], 20.0)?;
    check_near("10cqmax of (400,200)", laid.rect("b")[3], 40.0)
}

fn probe_exp_and_round() -> Result<(), String> {
    let laid = page(
        r#"
        #a { width: calc(10px * pow(2, 4)); height: calc(10px * sqrt(9)); }
        #b { width: hypot(30px, 40px); height: round(up, 21px, 10px); }
        #c { width: calc(10px * log(100, 10)); height: round(down, 29px, 10px); }
        "#,
        r#"<div id="a"></div><div id="b"></div><div id="c"></div>"#,
    );
    check_near("10px * pow(2,4)", laid.rect("a")[2], 160.0)?;
    check_near("10px * sqrt(9)", laid.rect("a")[3], 30.0)?;
    check_near("hypot(30px, 40px)", laid.rect("b")[2], 50.0)?;
    check_near("round(up, 21px, 10px)", laid.rect("b")[3], 30.0)?;
    check_near("10px * log(100, 10)", laid.rect("c")[2], 20.0)?;
    check_near("round(down, 29px, 10px)", laid.rect("c")[3], 20.0)
}

fn probe_font_logical_units() -> Result<(), String> {
    let laid = page(
        r#"
        #a { font-size: 20px; width: 5ic; height: 10vi; }
        #b { font-size: 20px; width: 10cap; height: 10vb; }
        "#,
        r#"<div id="a"></div><div id="b"></div>"#,
    );
    check_near("5ic at 20px", laid.rect("a")[2], 100.0)?;
    check_near("10vi of 800", laid.rect("a")[3], 80.0)?;
    check_near("10cap at 20px", laid.rect("b")[2], 140.0)?;
    check_near("10vb of 600", laid.rect("b")[3], 60.0)
}
