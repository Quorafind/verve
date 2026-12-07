//! 2. At-rules、级联与 CSS 自定义属性探针。

use super::{Category, Probe, Status, check_near, computed, page};

pub const PROBES: &[Probe] = &[
    Probe {
        category: Category::Cascade,
        id: "cascade.layer.order_and_important",
        name: "@layer 层序与 !important 反转",
        expected: Status::Supported,
        gap: "",
        run: probe_layer_order,
    },
    Probe {
        category: Category::Cascade,
        id: "cascade.keyword.revert_layer",
        name: "revert-layer 回滚至上一层声明",
        expected: Status::Supported,
        gap: "",
        run: probe_revert_layer,
    },
    Probe {
        category: Category::Cascade,
        id: "cascade.variables.inherit_fallback",
        name: "CSS 变量 var() 继承、回退与简写重展开",
        expected: Status::Supported,
        gap: "",
        run: probe_variables,
    },
    Probe {
        category: Category::Cascade,
        id: "cascade.media.range_single",
        name: "@media 媒体查询与单边范围语法",
        expected: Status::Supported,
        gap: "",
        run: probe_media_single_range,
    },
    Probe {
        category: Category::Cascade,
        id: "cascade.media.range_between",
        name: "@media 双边连续范围 (400px < width < 900px)",
        expected: Status::Supported,
        gap: "",
        run: probe_media_between_range,
    },
    Probe {
        category: Category::Cascade,
        id: "cascade.supports.condition_eval",
        name: "@supports 条件真假求值",
        expected: Status::Supported,
        gap: "",
        run: probe_supports_eval,
    },
    Probe {
        category: Category::Cascade,
        id: "cascade.container.size_query",
        name: "@container 尺寸容器查询",
        expected: Status::Supported,
        gap: "",
        run: probe_container_query,
    },
    Probe {
        category: Category::Cascade,
        id: "cascade.nesting.ampersand",
        name: "CSS Nesting (& 嵌套选择器规则)",
        expected: Status::Supported,
        gap: "",
        run: probe_css_nesting,
    },
    Probe {
        category: Category::Cascade,
        id: "cascade.property.typed_custom",
        name: "@property 类型化自定义属性 (inherits: false / initial-value)",
        expected: Status::Supported,
        gap: "",
        run: probe_at_property,
    },
    Probe {
        category: Category::Cascade,
        id: "cascade.shorthand.all_unset",
        name: "all: unset 全局重置简写",
        expected: Status::Supported,
        gap: "",
        run: probe_all_unset,
    },
    Probe {
        category: Category::Cascade,
        id: "cascade.keyword.revert_ua",
        name: "revert 关键字回退到 UA 样式表（而非 initial）",
        expected: Status::Supported,
        gap: "",
        run: probe_revert_ua,
    },
    Probe {
        category: Category::Cascade,
        id: "cascade.supports.modern_features",
        name: "@supports 现代特性与值校验 (subgrid / anchor() / scroll() / color)",
        expected: Status::Supported,
        gap: "",
        run: probe_supports_modern_features,
    },
    Probe {
        category: Category::Cascade,
        id: "cascade.scope.root_and_limit",
        name: "@scope (<root>) to (<limit>) 作用域隔离与就近优先级",
        expected: Status::Supported,
        gap: "",
        run: probe_at_scope,
    },
    Probe {
        category: Category::Cascade,
        id: "cascade.starting_style.entry_transition",
        name: "@starting-style 入场初态触发过渡",
        expected: Status::Supported,
        gap: "",
        run: probe_starting_style,
    },
];

fn probe_layer_order() -> Result<(), String> {
    let laid = page(
        r#"
        @layer base, theme;
        @layer theme { #a { width: 180px; } #b { width: 180px !important; } }
        @layer base  { #a { width: 80px; }  #b { width: 80px !important; } }
        div { height: 20px; }
        "#,
        r#"<div id="a"></div><div id="b"></div>"#,
    );
    check_near("theme beats base", laid.rect("a")[2], 180.0)?;
    check_near("!important reverses layer order", laid.rect("b")[2], 80.0)
}

fn probe_revert_layer() -> Result<(), String> {
    let laid = page(
        r#"
        @layer base { #t { width: 150px; height: 20px; } }
        @layer top  { #t { width: revert-layer; } }
        "#,
        r#"<div id="t"></div>"#,
    );
    check_near("reverted width", laid.rect("t")[2], 150.0)
}

fn probe_variables() -> Result<(), String> {
    let laid = page(
        r#"
        #p { --pad: 12px; }
        #c { padding: var(--pad) var(--missing, 20px); width: 100px; height: 20px; }
        "#,
        r#"<div id="p"><div id="c"></div></div>"#,
    );
    check_near("box width with var padding", laid.rect("c")[2], 140.0)?;
    check_near("box height with var padding", laid.rect("c")[3], 44.0)
}

fn probe_media_single_range() -> Result<(), String> {
    let laid = page(
        r#"
        #t { width: 50px; height: 20px; }
        @media (width >= 700px) and (max-width: 900px) { #t { width: 260px; } }
        "#,
        r#"<div id="t"></div>"#,
    );
    check_near("@media width", laid.rect("t")[2], 260.0)
}

fn probe_media_between_range() -> Result<(), String> {
    let laid = page(
        r#"
        #a { width: 50px; height: 20px; }
        #b { width: 50px; height: 20px; }
        @media (400px < width < 900px) { #a { width: 260px; } }
        @media (100px < width < 500px) { #b { width: 260px; } }
        "#,
        r#"<div id="a"></div><div id="b"></div>"#,
    );
    check_near("true between range (400<800<900)", laid.rect("a")[2], 260.0)?;
    check_near(
        "false between range (100<800<500) must not match",
        laid.rect("b")[2],
        50.0,
    )
}

fn probe_supports_eval() -> Result<(), String> {
    let laid = page(
        r#"
        #t { width: 100px; height: 20px; }
        @supports (not-a-real-css-prop: 123px) { #t { width: 300px; } }
        "#,
        r#"<div id="t"></div>"#,
    );
    check_near("@supports false should not apply", laid.rect("t")[2], 100.0)
}

fn probe_container_query() -> Result<(), String> {
    let laid = page(
        r#"
        #box { container-type: inline-size; width: 400px; }
        #child { width: 50px; height: 20px; }
        @container (min-width: 300px) { #child { width: 250px; } }
        "#,
        r#"<div id="box"><div id="child"></div></div>"#,
    );
    check_near("@container child width", laid.rect("child")[2], 250.0)
}

fn probe_css_nesting() -> Result<(), String> {
    let laid = page(
        r#"
        #parent {
            width: 200px;
            & > #child { width: 145px; height: 20px; }
        }
        "#,
        r#"<div id="parent"><div id="child"></div></div>"#,
    );
    check_near("nested child width", laid.rect("child")[2], 145.0)
}

fn probe_at_property() -> Result<(), String> {
    let mut laid = page(
        r#"
        @property --len {
            syntax: "<length>";
            inherits: false;
            initial-value: 75px;
        }
        #p { --len: 200px; }
        #c { width: var(--len); height: 20px; }
        "#,
        r#"<div id="p"><div id="c"></div></div>"#,
    );
    let w = computed(&mut laid, "c", "width")?;
    if w != "75px" {
        return Err(format!(
            "got width={w}, want 75px (non-inherited initial-value)"
        ));
    }
    check_near("non-inherited @property width", laid.rect("c")[2], 75.0)
}

fn probe_all_unset() -> Result<(), String> {
    let laid = page(
        r#"
        #t { width: 200px; height: 40px; padding: 15px; all: unset; display: block; }
        "#,
        r#"<div id="t"></div>"#,
    );
    check_near(
        "all: unset resets width to auto (800)",
        laid.rect("t")[2],
        800.0,
    )?;
    check_near(
        "all: unset resets height/padding to 0",
        laid.rect("t")[3],
        0.0,
    )
}

fn probe_revert_ua() -> Result<(), String> {
    let mut laid = page(
        r#"
        h1 { font-weight: 400; }
        #h { font-weight: revert; }
        "#,
        r#"<h1 id="h">Title</h1>"#,
    );
    let weight = computed(&mut laid, "h", "font-weight")?;
    if weight != "700" && weight != "bold" {
        return Err(format!(
            "h1 font-weight:revert got {weight:?}, want \"700\" (UA bold)"
        ));
    }
    Ok(())
}

fn probe_supports_modern_features() -> Result<(), String> {
    let laid = page(
        r#"
        #a { width: 50px; height: 20px; }
        #b { width: 50px; height: 20px; }
        #c { width: 50px; height: 20px; }
        #d { width: 50px; height: 20px; }
        @supports (grid-template-columns: subgrid) and (top: anchor(bottom)) and (animation-timeline: scroll()) {
            #a { width: 180px; }
        }
        @supports (grid-template-columns: masonry) { #b { width: 300px; } }
        @supports (color: not-a-color) { #c { width: 300px; } }
        @supports (animation-timeline: view()) { #d { width: 300px; } }
        "#,
        r#"<div id="a"></div><div id="b"></div><div id="c"></div><div id="d"></div>"#,
    );
    check_near("supported modern features apply", laid.rect("a")[2], 180.0)?;
    check_near("masonry must be false", laid.rect("b")[2], 50.0)?;
    check_near("invalid color must be false", laid.rect("c")[2], 50.0)?;
    check_near("view() must be false", laid.rect("d")[2], 50.0)
}

fn probe_at_scope() -> Result<(), String> {
    let laid = page(
        r#"
        div { height: 20px; }
        .card, .item, .p { width: 50px; }
        @scope (.card) to (.donut) {
            :scope { width: 240px; }
            .item { width: 160px; }
        }
        @scope (.inner) { .p { width: 140px; } }
        @scope (.outer) { .p { width: 220px; } }
        "#,
        r#"
        <div id="card" class="card">
            <div id="in" class="item"></div>
            <div class="donut"><div id="nested" class="item"></div></div>
        </div>
        <div id="out" class="item"></div>
        <div class="outer"><div class="inner"><div id="prox" class="p"></div></div></div>
        "#,
    );
    check_near(":scope root width", laid.rect("card")[2], 240.0)?;
    check_near("in-scope item width", laid.rect("in")[2], 160.0)?;
    check_near("donut limit excludes nested", laid.rect("nested")[2], 50.0)?;
    check_near("outside scope unchanged", laid.rect("out")[2], 50.0)?;
    check_near(
        "nearer @scope wins by proximity",
        laid.rect("prox")[2],
        140.0,
    )
}

fn probe_starting_style() -> Result<(), String> {
    let mut laid = page(
        r#"
        #plain { width: 100px; height: 20px; opacity: 1; }
        #t { width: 200px; height: 20px; opacity: 1; transition: opacity 200ms linear; }
        @starting-style { #plain, #t { opacity: 0; } }
        "#,
        r#"<div id="plain"></div><div id="t"></div>"#,
    );
    // 无 transition 的常规元素终态不应被 @starting-style 污染
    let steady = computed(&mut laid, "plain", "opacity")?;
    if steady != "1" {
        return Err(format!(
            "@starting-style 污染了常规元素终态 opacity={steady:?}，期望 \"1\""
        ));
    }
    // 切换 display:none -> block 后，应从 @starting-style 的 opacity:0 过渡到 1
    laid.runtime
        .eval("document.getElementById('t').style.display = 'none';")
        .map_err(|e| e.to_string())?;
    let _ = laid.document.update();
    laid.runtime
        .eval("document.getElementById('t').style.display = 'block';")
        .map_err(|e| e.to_string())?;
    let _ = laid.document.update();
    let _ = laid.document.frame(&mut laid.runtime, 200.0);
    let _ = laid.document.frame(&mut laid.runtime, 300.0);
    let mid = computed(&mut laid, "t", "opacity")?;
    let mid_f: f32 = mid.parse().unwrap_or(1.0);
    if !(0.2..=0.8).contains(&mid_f) {
        return Err(format!(
            "@starting-style 入场过渡中点 opacity={mid:?}，期望约 0.5"
        ));
    }
    let _ = laid.document.frame(&mut laid.runtime, 500.0);
    let done = computed(&mut laid, "t", "opacity")?;
    if done != "1" {
        return Err(format!(
            "@starting-style 过渡结束后 opacity={done:?}，期望 \"1\""
        ));
    }
    Ok(())
}
