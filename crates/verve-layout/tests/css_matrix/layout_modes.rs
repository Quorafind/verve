//! 6. 现代布局模式（Flexbox / Grid / Table / Multi-column / Writing Modes）探针。

use super::{Category, Probe, Status, check_near, check_rect, page};

pub const PROBES: &[Probe] = &[
    Probe {
        category: Category::LayoutModes,
        id: "layout.flex.grow_wrap_gap_order",
        name: "Flexbox (flex-grow / wrap / gap / order / align)",
        expected: Status::Supported,
        gap: "",
        run: probe_flexbox,
    },
    Probe {
        category: Category::LayoutModes,
        id: "layout.grid.tracks_areas_autofit",
        name: "CSS Grid (fr / minmax / repeat(auto-fit) / grid-template-areas)",
        expected: Status::Supported,
        gap: "",
        run: probe_grid,
    },
    Probe {
        category: Category::LayoutModes,
        id: "layout.table.html_spans_hints",
        name: "HTML Table (colspan / rowspan / border-spacing / 表现属性与 <center>)",
        expected: Status::Supported,
        gap: "",
        run: probe_table_basic,
    },
    Probe {
        category: Category::LayoutModes,
        id: "layout.grid.subgrid",
        name: "CSS Subgrid (grid-template-columns: subgrid)",
        expected: Status::Unsupported,
        gap: "grid.rs 显式跳过 subgrid 退回空模板",
        run: probe_subgrid,
    },
    Probe {
        category: Category::LayoutModes,
        id: "layout.grid.template_shorthand",
        name: "grid-template 复合简写 (rows / columns)",
        expected: Status::Partial,
        gap: "shorthand.rs 未展开 grid-template / grid 复合简写",
        run: probe_grid_template_shorthand,
    },
    Probe {
        category: Category::LayoutModes,
        id: "layout.table.anonymous_cells",
        name: "CSS Table 匿名行/表盒补全（无 <table> 的 display: table-cell）",
        expected: Status::Partial,
        gap: "tree.rs 仅把显式 display:table 容器下的行/格转为 Grid，未补全匿名 table/row 盒",
        run: probe_table_anonymous,
    },
    Probe {
        category: Category::LayoutModes,
        id: "layout.table.caption_side_bottom",
        name: "Table caption-side: bottom 标题置底",
        expected: Status::Partial,
        gap: "tree.rs 固定将 caption 放在第 1 行，未读取 caption-side: bottom",
        run: probe_caption_bottom,
    },
    Probe {
        category: Category::LayoutModes,
        id: "layout.table.thead_tfoot_reorder",
        name: "Table <thead> / <tfoot> 按视觉首尾重排",
        expected: Status::Partial,
        gap: "tree.rs 按 DOM 源码顺序排列 row-group，未将 tfoot 移至表格底部",
        run: probe_tfoot_reorder,
    },
    Probe {
        category: Category::LayoutModes,
        id: "layout.multicol.column_count",
        name: "Multi-column 多栏布局 (column-count / column-gap)",
        expected: Status::Unsupported,
        gap: "未实现 CSS Multi-column 分栏排版",
        run: probe_multicol,
    },
    Probe {
        category: Category::LayoutModes,
        id: "layout.writing_mode.vertical_rl",
        name: "Writing Modes 竖排布局 (writing-mode: vertical-rl)",
        expected: Status::Unsupported,
        gap: "仅记录继承属性，布局引擎与逻辑属性映射全按 horizontal-tb 计算",
        run: probe_writing_mode,
    },
];

fn probe_flexbox() -> Result<(), String> {
    let laid = page(
        r#"
        #f { display: flex; width: 320px; gap: 20px; align-items: center; height: 100px; }
        #a { flex: 1; height: 40px; order: 2; }
        #b { flex: 2; height: 20px; order: 1; }
        "#,
        r#"<div id="f"><div id="a"></div><div id="b"></div></div>"#,
    );
    // 可用宽 320 - 20 = 300: b(order 1, flex 2)=200@x=0, a(order 2, flex 1)=100@x=220
    check_rect(&laid, "b", [0.0, 40.0, 200.0, 20.0])?;
    check_rect(&laid, "a", [220.0, 30.0, 100.0, 40.0])
}

fn probe_grid() -> Result<(), String> {
    let laid = page(
        r#"
        #g {
            display: grid; width: 320px; gap: 20px;
            grid-template-columns: 100px 1fr;
            grid-template-rows: 40px 60px;
            grid-template-areas: "head head" "side main";
        }
        #h { grid-area: head; }
        #s { grid-area: side; }
        #m { grid-area: main; }
        "#,
        r#"<div id="g"><div id="h"></div><div id="s"></div><div id="m"></div></div>"#,
    );
    check_rect(&laid, "h", [0.0, 0.0, 320.0, 40.0])?;
    check_rect(&laid, "s", [0.0, 60.0, 100.0, 60.0])?;
    check_rect(&laid, "m", [120.0, 60.0, 200.0, 60.0])
}

fn probe_table_basic() -> Result<(), String> {
    let laid = page(
        r#"table { width: 400px; }"#,
        r#"<center><table id="tb" cellspacing="0" cellpadding="0" width="400">
            <tr><td id="c1" width="100" height="30">A</td><td id="c2">B</td></tr>
            <tr><td id="c3" colspan="2" height="20">C</td></tr>
        </table></center>"#,
    );
    // <center> 使 400px 表格在 800px 内居中 -> x=200
    check_near("centered table x", laid.rect("tb")[0], 200.0)?;
    check_near("fixed col1 width", laid.rect("c1")[2], 100.0)?;
    check_near("flex col2 width", laid.rect("c2")[2], 300.0)?;
    check_near("colspan=2 width", laid.rect("c3")[2], 400.0)
}

fn probe_subgrid() -> Result<(), String> {
    let laid = page(
        r#"
        #outer { display: grid; grid-template-columns: 80px 120px; width: 200px; }
        #inner { display: grid; grid-column: 1 / -1; grid-template-columns: subgrid; }
        #a { height: 20px; }
        #b { height: 20px; }
        "#,
        r#"<div id="outer"><div id="inner"><div id="a"></div><div id="b"></div></div></div>"#,
    );
    check_near("subgrid col1", laid.rect("a")[2], 80.0)?;
    check_near("subgrid col2", laid.rect("b")[2], 120.0)
}

fn probe_grid_template_shorthand() -> Result<(), String> {
    let laid = page(
        r#"
        #g { display: grid; width: 300px; grid-template: 50px / 100px 200px; }
        "#,
        r#"<div id="g"><div id="a"></div><div id="b"></div></div>"#,
    );
    check_rect(&laid, "a", [0.0, 0.0, 100.0, 50.0])?;
    check_rect(&laid, "b", [100.0, 0.0, 200.0, 50.0])
}

fn probe_table_anonymous() -> Result<(), String> {
    let laid = page(
        r#"
        #a, #b { display: table-cell; width: 120px; height: 40px; }
        "#,
        r#"<div id="a"></div><div id="b"></div>"#,
    );
    // 两个相邻 display:table-cell 应自动包裹在匿名 table-row 内并排显示
    check_near("b beside a x", laid.rect("b")[0], 120.0)?;
    check_near("b same row y", laid.rect("b")[1], 0.0)
}

fn probe_caption_bottom() -> Result<(), String> {
    let laid = page(
        r#"
        table { border-collapse: collapse; width: 200px; }
        caption { caption-side: bottom; height: 25px; }
        td { height: 50px; }
        "#,
        r#"<table><caption id="cap">Cap</caption><tr><td id="cell">X</td></tr></table>"#,
    );
    if laid.rect("cap")[1] + 0.5 < laid.rect("cell")[1] + laid.rect("cell")[3] {
        return Err(format!(
            "caption y={} 应在 cell bottom={} 下方",
            laid.rect("cap")[1],
            laid.rect("cell")[1] + laid.rect("cell")[3]
        ));
    }
    Ok(())
}

fn probe_tfoot_reorder() -> Result<(), String> {
    let laid = page(
        r#"table { border-collapse: collapse; width: 200px; } td { height: 30px; }"#,
        r#"<table>
            <tfoot><tr><td id="ft">Foot</td></tr></tfoot>
            <tbody><tr><td id="bd">Body</td></tr></tbody>
        </table>"#,
    );
    if laid.rect("ft")[1] <= laid.rect("bd")[1] {
        return Err(format!(
            "tfoot y={} 应排在 tbody y={} 下方",
            laid.rect("ft")[1],
            laid.rect("bd")[1]
        ));
    }
    Ok(())
}

fn probe_multicol() -> Result<(), String> {
    let laid = page(
        r#"
        #m { column-count: 2; column-gap: 20px; width: 220px; }
        .item { height: 40px; }
        "#,
        r#"<div id="m"><div id="a" class="item"></div><div id="b" class="item"></div></div>"#,
    );
    // 2 列下每列宽 100px，b 应换列到 x=120, y=0
    check_near("col1 width", laid.rect("a")[2], 100.0)?;
    check_near("col2 x", laid.rect("b")[0], 120.0)
}

fn probe_writing_mode() -> Result<(), String> {
    let laid = page(
        r#"
        #v { writing-mode: vertical-rl; width: 200px; height: 200px; }
        #a { inline-size: 80px; block-size: 40px; }
        "#,
        r#"<div id="v"><div id="a"></div></div>"#,
    );
    // vertical-rl 下 inline-size 为高度 80px，block-size 为宽度 40px
    check_near("vertical block-size -> width", laid.rect("a")[2], 40.0)?;
    check_near("vertical inline-size -> height", laid.rect("a")[3], 80.0)
}
