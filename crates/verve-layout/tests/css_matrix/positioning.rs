//! 5. 定位、浮动、层叠上下文与包含块特性探针。

use super::{Category, Probe, Status, check_near, check_rect, page};

pub const PROBES: &[Probe] = &[
    Probe {
        category: Category::Positioning,
        id: "pos.abs_fixed.containing_block",
        name: "position: absolute / fixed 含 transform 固定包含块与居中",
        expected: Status::Supported,
        gap: "",
        run: probe_abs_fixed_cb,
    },
    Probe {
        category: Category::Positioning,
        id: "pos.sticky.pixel_offset",
        name: "position: sticky 像素偏移滚动吸顶",
        expected: Status::Supported,
        gap: "",
        run: probe_sticky_px,
    },
    Probe {
        category: Category::Positioning,
        id: "pos.float.shrink_clear_bfc",
        name: "float 自动收缩、clear 与 display: flow-root BFC",
        expected: Status::Supported,
        gap: "",
        run: probe_float_clear_bfc,
    },
    Probe {
        category: Category::Positioning,
        id: "pos.stacking.z_index_hit_order",
        name: "z-index 层叠上下文与命中/绘制序",
        expected: Status::Supported,
        gap: "",
        run: probe_z_index_stacking,
    },
    Probe {
        category: Category::Positioning,
        id: "pos.display.contents",
        name: "display: contents 子项直接参与父级 Flex/Grid",
        expected: Status::Supported,
        gap: "",
        run: probe_display_contents,
    },
    Probe {
        category: Category::Positioning,
        id: "pos.sticky.percent_offset",
        name: "position: sticky 百分比偏移 (top: 10%)",
        expected: Status::Partial,
        gap: "props.rs sticky_insets 仅解析像素值，百分比偏移被忽略为 None",
        run: probe_sticky_percent,
    },
    Probe {
        category: Category::Positioning,
        id: "pos.float.invalid_keyword_ignored",
        name: "未知 float 值容错忽略为 none",
        expected: Status::Partial,
        gap: "props.rs 将未知 float 关键字错误回退为 float: left 而非 none",
        run: probe_float_invalid,
    },
    Probe {
        category: Category::Positioning,
        id: "pos.direction.rtl_block_align",
        name: "RTL 块级子盒右对齐与水平过约束 (direction: rtl)",
        expected: Status::Partial,
        gap: "块级过约束与自动水平定位沿用 LTR 左对齐，未按 direction: rtl 靠右排布",
        run: probe_rtl_block_align,
    },
    Probe {
        category: Category::Positioning,
        id: "pos.anchor.positioning",
        name: "CSS Anchor Positioning (anchor-name / position-anchor / anchor())",
        expected: Status::Unsupported,
        gap: "未实现锚点定位属性与 anchor() 函数",
        run: probe_anchor_positioning,
    },
    Probe {
        category: Category::Positioning,
        id: "pos.top_layer.dialog_backdrop",
        name: "Top Layer (<dialog showModal> 脱离父 overflow:hidden 裁切)",
        expected: Status::Unsupported,
        gap: "未实现浏览器 Top Layer 顶层栈与 ::backdrop 绘制",
        run: probe_top_layer,
    },
];

fn probe_abs_fixed_cb() -> Result<(), String> {
    let laid = page(
        r#"
        #wrap { position: relative; width: 300px; height: 200px; margin: 50px; transform: translateX(0px); }
        #abs { position: absolute; left: 0; right: 0; top: 10px; width: 100px; height: 40px; margin: 0 auto; }
        #fix { position: fixed; left: 20px; top: 30px; width: 50px; height: 20px; }
        "#,
        r#"<div id="wrap"><div id="abs"></div><div id="fix"></div></div>"#,
    );
    // abs 在 300px 内水平居中 -> x = 50 + 100 = 150, y = 50 + 10 = 60
    check_rect(&laid, "abs", [150.0, 60.0, 100.0, 40.0])?;
    // transform 使 wrap 成为 fixed 包含块 -> x = 50 + 20 = 70, y = 50 + 30 = 80
    check_rect(&laid, "fix", [70.0, 80.0, 50.0, 20.0])
}

fn probe_sticky_px() -> Result<(), String> {
    let mut laid = page(
        r#"
        #sc { width: 200px; height: 100px; overflow: auto; }
        #pad { height: 60px; }
        #st { position: sticky; top: 10px; height: 20px; }
        #tail { height: 300px; }
        "#,
        r#"<div id="sc"><div id="pad"></div><div id="st"></div><div id="tail"></div></div>"#,
    );
    check_near("initial sticky y", laid.rect("st")[1], 60.0)?;
    laid.scroll_to("sc", 0.0, 100.0);
    // 滚动 100px 后 sticky 吸附在视口 top: 10px -> 内容坐标 100 + 10 = 110，屏幕坐标 10
    let y = laid.rect("st")[1];
    check_near("scrolled sticky y", y, 10.0)
}

fn probe_float_clear_bfc() -> Result<(), String> {
    let laid = page(
        r#"
        #bfc { display: flow-root; width: 300px; }
        #f { float: left; font-size: 16px; }
        #f > span { display: block; }
        #clr { clear: left; height: 20px; }
        "#,
        r#"<div id="bfc"><div id="f"><span>ABCD</span></div><div id="clr"></div></div>"#,
    );
    // auto-width float 内 block 叶子应收缩到 4 * 8 = 32px
    check_near("shrink-to-fit float width", laid.rect("f")[2], 32.0)?;
    // clear:left 应位于 float 之下，且 BFC 包含两者高度
    let f_h = laid.rect("f")[3];
    check_near("clear y", laid.rect("clr")[1], f_h)?;
    check_near(
        "bfc encloses float + clear",
        laid.rect("bfc")[3],
        f_h + 20.0,
    )
}

fn probe_z_index_stacking() -> Result<(), String> {
    let laid = page(
        r#"
        #a { position: absolute; left: 0; top: 0; width: 100px; height: 100px; z-index: 10; }
        #b { position: absolute; left: 0; top: 0; width: 100px; height: 100px; z-index: 2; }
        "#,
        r#"<div id="a"></div><div id="b"></div>"#,
    );
    let hit = laid.engine.hit_test(50.0, 50.0).map(|n| laid.name(n));
    if hit.as_deref() != Some("a") {
        return Err(format!("z-index hit got {hit:?}, want Some(\"a\")"));
    }
    Ok(())
}

fn probe_display_contents() -> Result<(), String> {
    let laid = page(
        r#"
        #flex { display: flex; width: 200px; }
        #wrap { display: contents; }
        .item { width: 60px; height: 30px; }
        "#,
        r#"<div id="flex"><div id="wrap"><div id="i1" class="item"></div><div id="i2" class="item"></div></div></div>"#,
    );
    check_near("i1 x", laid.rect("i1")[0], 0.0)?;
    check_near("i2 x", laid.rect("i2")[0], 60.0)
}

fn probe_sticky_percent() -> Result<(), String> {
    let mut laid = page(
        r#"
        #sc { width: 200px; height: 200px; overflow: auto; }
        #pad { height: 80px; }
        #st { position: sticky; top: 10%; height: 20px; }
        #tail { height: 400px; }
        "#,
        r#"<div id="sc"><div id="pad"></div><div id="st"></div><div id="tail"></div></div>"#,
    );
    laid.scroll_to("sc", 0.0, 120.0);
    // 10% of 200px = 20px
    check_near("sticky top:10% y", laid.rect("st")[1], 20.0)
}

fn probe_float_invalid() -> Result<(), String> {
    let laid = page(
        r#"
        #a { float: bogus-side; width: 100px; height: 40px; }
        #b { width: 100px; height: 40px; }
        "#,
        r#"<div id="a"></div><div id="b"></div>"#,
    );
    // 合法行为应忽略非法 float，b 排在 a 下方 (y=40)
    check_near("b y after ignored float", laid.rect("b")[1], 40.0)
}

fn probe_rtl_block_align() -> Result<(), String> {
    let laid = page(
        r#"
        #box { direction: rtl; width: 200px; }
        #c { width: 60px; height: 30px; margin-inline-start: 25px; }
        "#,
        r#"<div id="box"><div id="c"></div></div>"#,
    );
    // RTL 块级过约束下应靠右对齐：200 - 25 - 60 = 115
    check_near("rtl block child x", laid.rect("c")[0], 115.0)
}

fn probe_anchor_positioning() -> Result<(), String> {
    let laid = page(
        r#"
        #anc { anchor-name: --a; margin-left: 100px; width: 80px; height: 40px; }
        #tip { position: absolute; position-anchor: --a; left: anchor(right); top: anchor(top); width: 50px; height: 20px; }
        "#,
        r#"<div id="anc"></div><div id="tip"></div>"#,
    );
    check_near("anchored tip x", laid.rect("tip")[0], 180.0)
}

fn probe_top_layer() -> Result<(), String> {
    let laid = super::page_with_script(
        r#"
        #clip { overflow: hidden; width: 100px; height: 100px; }
        #dlg { width: 200px; height: 80px; padding: 0; border: 0; }
        "#,
        r#"<div id="clip"><dialog id="dlg">Hi</dialog></div>"#,
        r#"document.getElementById('dlg').showModal();"#,
    );
    // 模态 dialog 应在 800×600 视口居中（x=300, y=260），不受 #clip 100×100 约束
    check_near("modal dialog centered x", laid.rect("dlg")[0], 300.0)
}
