//! 1. 选择器与伪类/伪元素特性探针。

use verve_layout::PaintItem;

use super::{Category, Probe, Status, check_near, computed, page, page_with_script};

pub const PROBES: &[Probe] = &[
    Probe {
        category: Category::Selectors,
        id: "sel.attr.operators_case",
        name: "属性选择器 (=, *=, ^=, $=, ~=, |=, i)",
        expected: Status::Supported,
        gap: "",
        run: probe_attr_operators,
    },
    Probe {
        category: Category::Selectors,
        id: "sel.functional.is_where_not",
        name: ":is() / :where() (0 特异性) / :not()",
        expected: Status::Supported,
        gap: "",
        run: probe_is_where_not,
    },
    Probe {
        category: Category::Selectors,
        id: "sel.relational.has",
        name: ":has() 关系选择器",
        expected: Status::Supported,
        gap: "",
        run: probe_has,
    },
    Probe {
        category: Category::Selectors,
        id: "sel.structural.nth_child_of_s",
        name: ":nth-child(An+B of S) 结构伪类",
        expected: Status::Supported,
        gap: "",
        run: probe_nth_child_of,
    },
    Probe {
        category: Category::Selectors,
        id: "sel.pseudo.before_after_box",
        name: "::before / ::after 伪元素生成布局盒",
        expected: Status::Supported,
        gap: "",
        run: probe_before_after_box,
    },
    Probe {
        category: Category::Selectors,
        id: "sel.shadow.host_slotted_part",
        name: "Shadow DOM :host / ::slotted / ::part",
        expected: Status::Supported,
        gap: "",
        run: probe_shadow_selectors,
    },
    Probe {
        category: Category::Selectors,
        id: "sel.functional.is_forgiving",
        name: ":is() / :where() 容错选择器列表",
        expected: Status::Partial,
        gap: ":is() 内部任一未知选择器会导致整条规则解析失败，未实现 forgiving list",
        run: probe_forgiving_is,
    },
    Probe {
        category: Category::Selectors,
        id: "sel.pseudo.first_letter_box",
        name: "::first-letter 伪元素生成独立样式盒",
        expected: Status::Partial,
        gap: "verve-dom 计算了 ::first-letter 样式，但 verve-layout 未生成对应首字盒",
        run: probe_first_letter,
    },
    Probe {
        category: Category::Selectors,
        id: "sel.pseudo.placeholder_paint",
        name: "::placeholder 自定义颜色在控件中生效",
        expected: Status::Partial,
        gap: "verve-dom 支持 ::placeholder 计算值，但 verve-layout 控件仍写死默认灰色",
        run: probe_placeholder_paint,
    },
    Probe {
        category: Category::Selectors,
        id: "sel.state.target",
        name: ":target 锚点状态伪类",
        expected: Status::Unsupported,
        gap: ":target 在选择器求值器中硬编码返回 false (Pseudo::Never)",
        run: probe_target_pseudo,
    },
    Probe {
        category: Category::Selectors,
        id: "sel.state.invalid_validity",
        name: ":invalid 表单校验状态伪类",
        expected: Status::Unsupported,
        gap: ":invalid 硬编码返回 false，:valid 硬编码返回 true",
        run: probe_invalid_pseudo,
    },
];

fn probe_attr_operators() -> Result<(), String> {
    let mut laid = page(
        r#"
        [data-k*="SPAN" i][data-k^="pre"][data-k$="end"] { width: 123px; height: 20px; }
        "#,
        r#"<div id="t" data-k="pre-span-end"></div>"#,
    );
    check_near("width", laid.rect("t")[2], 123.0)?;
    let w = computed(&mut laid, "t", "width")?;
    if w != "123px" {
        return Err(format!("computed width={w}"));
    }
    Ok(())
}

fn probe_is_where_not() -> Result<(), String> {
    let laid = page(
        r#"
        :where(#t) { width: 50px; height: 20px; }
        div:not(.other) { width: 140px; }
        :is(.a, .b) { height: 44px; }
        "#,
        r#"<div id="t" class="b"></div>"#,
    );
    check_near("width", laid.rect("t")[2], 140.0)?;
    check_near("height", laid.rect("t")[3], 44.0)
}

fn probe_has() -> Result<(), String> {
    let laid = page(
        r#"
        .card { width: 100px; height: 20px; }
        .card:has(> .badge) { width: 220px; }
        "#,
        r#"<div id="a" class="card"><span class="badge"></span></div>
           <div id="b" class="card"><span></span></div>"#,
    );
    check_near("with badge", laid.rect("a")[2], 220.0)?;
    check_near("without badge", laid.rect("b")[2], 100.0)
}

fn probe_nth_child_of() -> Result<(), String> {
    let laid = page(
        r#"
        div { width: 50px; height: 10px; }
        div:nth-child(2 of .hit) { width: 180px; }
        "#,
        r#"<div id="d1" class="hit"></div>
           <div id="d2"></div>
           <div id="d3" class="hit"></div>"#,
    );
    check_near("d1", laid.rect("d1")[2], 50.0)?;
    check_near("d3", laid.rect("d3")[2], 180.0)
}

fn probe_before_after_box() -> Result<(), String> {
    let laid = page(
        r#"
        #wrap { display: flex; }
        #wrap::before { content: ""; display: block; width: 60px; height: 30px; }
        #inner { width: 40px; height: 30px; }
        "#,
        r#"<div id="wrap"><div id="inner"></div></div>"#,
    );
    check_near("inner shifted by ::before", laid.rect("inner")[0], 60.0)
}

fn probe_shadow_selectors() -> Result<(), String> {
    let laid = page_with_script(
        r#"#host::part(btn) { height: 52px; }"#,
        r#"<div id="host"></div>"#,
        r#"
        const host = document.getElementById('host');
        const root = host.attachShadow({ mode: 'open' });
        root.innerHTML = '<style>:host { display: block; width: 200px; } button { width: 90px; height: 20px; border: 0; padding: 0; }</style><button id="b" part="btn">OK</button>';
        "#,
    );
    check_near("host width", laid.rect("host")[2], 200.0)?;
    check_near("part height", laid.rect("b")[3], 52.0)
}

fn probe_forgiving_is() -> Result<(), String> {
    let laid = page(
        r#"
        #t { width: 50px; height: 20px; }
        :is(#t, :unknown-future-pseudo(123)) { width: 160px; }
        "#,
        r#"<div id="t"></div>"#,
    );
    check_near("forgiving :is width", laid.rect("t")[2], 160.0)
}

fn probe_first_letter() -> Result<(), String> {
    let laid = page(
        r#"
        p { font-size: 16px; line-height: 20px; }
        p::first-letter { font-size: 48px; color: rgb(255, 0, 0); }
        "#,
        r#"<p id="p">Hello</p>"#,
    );
    let has_large_glyph = laid.list().items.iter().any(|item| match item {
        PaintItem::Glyphs { size, .. } => *size >= 40.0,
        _ => false,
    });
    if has_large_glyph {
        Ok(())
    } else {
        Err("DisplayList 中未发现 font-size>=40px 的 ::first-letter 字形".into())
    }
}

fn probe_placeholder_paint() -> Result<(), String> {
    let laid = page(
        r#"
        input { width: 200px; height: 30px; }
        input::placeholder { color: rgb(255, 0, 0); }
        "#,
        r#"<input id="inp" placeholder="Type here">"#,
    );
    let has_red_placeholder = laid.list().items.iter().any(|item| match item {
        PaintItem::Control { look, .. } => look.color[0] > 0.9 && look.color[1] < 0.1,
        PaintItem::Glyphs { color, .. } => color[0] > 0.9 && color[1] < 0.1,
        _ => false,
    });
    if has_red_placeholder {
        Ok(())
    } else {
        Err("placeholder 未使用 ::placeholder 指定的红色绘制".into())
    }
}

fn probe_target_pseudo() -> Result<(), String> {
    let laid = page_with_script(
        r#"
        #sec { width: 50px; height: 20px; }
        #sec:target { width: 210px; }
        "#,
        r#"<div id="sec"></div>"#,
        r#"location.hash = '#sec';"#,
    );
    check_near(":target width", laid.rect("sec")[2], 210.0)
}

fn probe_invalid_pseudo() -> Result<(), String> {
    let laid = page(
        r#"
        input { width: 80px; height: 20px; border: 0; padding: 0; }
        input:invalid { width: 240px; }
        "#,
        r#"<input id="req" required value="">"#,
    );
    check_near(":invalid width", laid.rect("req")[2], 240.0)
}
