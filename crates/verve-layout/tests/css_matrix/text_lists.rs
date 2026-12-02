//! 7. 文本、行内排版与列表/计数器特性探针。

use verve_layout::PaintItem;

use super::{Category, Probe, Status, check_near, page};

pub const PROBES: &[Probe] = &[
    Probe {
        category: Category::TextLists,
        id: "text.wrap.white_space_word_break",
        name: "white-space (nowrap / pre-wrap) 与 word-break: break-all",
        expected: Status::Supported,
        gap: "",
        run: probe_white_space_wrap,
    },
    Probe {
        category: Category::TextLists,
        id: "text.overflow.ellipsis_line_clamp",
        name: "text-overflow: ellipsis 与 -webkit-line-clamp",
        expected: Status::Supported,
        gap: "",
        run: probe_ellipsis_clamp,
    },
    Probe {
        category: Category::TextLists,
        id: "text.list.counters_and_marker",
        name: "CSS Counters (counter-reset/increment) 与列表标记",
        expected: Status::Supported,
        gap: "",
        run: probe_counters_and_markers,
    },
    Probe {
        category: Category::TextLists,
        id: "text.decoration.wavy",
        name: "text-decoration: underline wavy 波浪下划线绘制",
        expected: Status::Supported,
        gap: "",
        run: probe_wavy_decoration,
    },
    Probe {
        category: Category::TextLists,
        id: "text.decoration.dashed_dotted_double",
        name: "text-decoration-style: dashed / dotted / double 区分绘制",
        expected: Status::Partial,
        gap: "PaintItem::Decoration 仅有 wavy: bool，dashed/dotted/double 全部退化为实线",
        run: probe_dashed_decoration,
    },
    Probe {
        category: Category::TextLists,
        id: "text.shadow.multiple_and_blur",
        name: "text-shadow 多重阴影（与模糊半径）",
        expected: Status::Partial,
        gap: "inline/style.rs 仅读取第一层阴影且忽略模糊半径",
        run: probe_multi_text_shadow,
    },
    Probe {
        category: Category::TextLists,
        id: "text.quotes.custom_property",
        name: "quotes 属性自定义 open-quote / close-quote 字符",
        expected: Status::Partial,
        gap: "flow.rs / marker.rs 硬编码英文弯引号，未读取 quotes 属性",
        run: probe_custom_quotes,
    },
    Probe {
        category: Category::TextLists,
        id: "text.counter_style.cjk_decimal",
        name: "CJK 列表计数样式 (cjk-decimal / simp-chinese-informal)",
        expected: Status::Unsupported,
        gap: "marker.rs 未实现 CJK 计数系统和 @counter-style，全部回退 decimal",
        run: probe_cjk_counter_style,
    },
    Probe {
        category: Category::TextLists,
        id: "text.wrap.hyphens_auto",
        name: "hyphens: auto 自动断词连字符",
        expected: Status::Unsupported,
        gap: "未实现连字符词典与 hyphens 排版",
        run: probe_hyphens,
    },
];

fn probe_white_space_wrap() -> Result<(), String> {
    let laid = page(
        r#"
        div { font-size: 16px; line-height: 20px; width: 40px; }
        #nw { white-space: nowrap; }
        #ba { word-break: break-all; }
        "#,
        r#"<div id="nw">Hello World Wide</div><div id="ba">ABCDEFGHIJ</div>"#,
    );
    // nowrap 始终 1 行 = 20px
    check_near("nowrap height", laid.rect("nw")[3], 20.0)?;
    // break-all: 40px 每行 5 个 8px 字符，10 字符分 2 行 = 40px
    check_near("break-all height", laid.rect("ba")[3], 40.0)
}

fn probe_ellipsis_clamp() -> Result<(), String> {
    let laid = page(
        r#"
        #el { width: 48px; font-size: 16px; line-height: 20px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
        #cl { width: 40px; font-size: 16px; line-height: 20px; display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 2; overflow: hidden; }
        "#,
        r#"<div id="el">ABCDEFGHIJKLMNOP</div><div id="cl">AA BB CC DD EE FF GG HH</div>"#,
    );
    check_near("ellipsis single line height", laid.rect("el")[3], 20.0)?;
    check_near("line-clamp=2 height", laid.rect("cl")[3], 40.0)?;
    let has_ellipsis_glyph = laid.list().items.iter().any(|item| match item {
        PaintItem::Glyphs { glyphs, .. } => glyphs.iter().any(|g| g.id == u32::from('…')),
        _ => false,
    });
    if !has_ellipsis_glyph {
        return Err("DisplayList 字形中未发现省略号 '…'".into());
    }
    Ok(())
}

fn probe_counters_and_markers() -> Result<(), String> {
    let laid = page(
        r#"
        #list { counter-reset: sec; font-size: 16px; }
        .item { counter-increment: sec; }
        .item::before { content: counter(sec) "."; }
        "#,
        r#"<div id="list"><div class="item">A</div><div class="item">B</div></div>"#,
    );
    let glyph_chars: String = laid
        .list()
        .items
        .iter()
        .filter_map(|item| match item {
            PaintItem::Glyphs { glyphs, .. } => Some(glyphs),
            _ => None,
        })
        .flat_map(|gs| gs.iter())
        .filter_map(|g| char::from_u32(g.id))
        .collect();
    if !glyph_chars.contains("1.") || !glyph_chars.contains("2.") {
        return Err(format!("计数器文本未出现在字形中: {glyph_chars:?}"));
    }
    Ok(())
}

fn probe_wavy_decoration() -> Result<(), String> {
    let laid = page(
        r#"#t { font-size: 16px; text-decoration: underline wavy red; }"#,
        r#"<div id="t">Hello</div>"#,
    );
    let has_wavy = laid
        .list()
        .items
        .iter()
        .any(|i| matches!(i, PaintItem::Decoration { wavy: true, .. }));
    if has_wavy {
        Ok(())
    } else {
        Err("未找到 wavy=true 的 PaintItem::Decoration".into())
    }
}

fn probe_dashed_decoration() -> Result<(), String> {
    let solid = page(
        r#"#t { font-size: 16px; text-decoration: underline solid red; }"#,
        r#"<div id="t">Hello</div>"#,
    );
    let dashed = page(
        r#"#t { font-size: 16px; text-decoration: underline dashed red; }"#,
        r#"<div id="t">Hello</div>"#,
    );
    if *solid.list().items == *dashed.list().items {
        Err("text-decoration-style: dashed 与 solid 产出完全一致".into())
    } else {
        Ok(())
    }
}

fn probe_multi_text_shadow() -> Result<(), String> {
    let laid = page(
        r#"#t { font-size: 16px; text-shadow: 2px 2px 0 red, 4px 4px 0 blue; }"#,
        r#"<div id="t">Hi</div>"#,
    );
    let glyph_runs = laid
        .list()
        .items
        .iter()
        .filter(|i| matches!(i, PaintItem::Glyphs { .. }))
        .count();
    // 原文 1 次 + 2 层阴影 = 至少 3 个 Glyphs 项
    if glyph_runs < 3 {
        return Err(format!(
            "期望 >=3 个 Glyphs（1 原文 + 2 阴影），实测 {glyph_runs}"
        ));
    }
    Ok(())
}

fn probe_custom_quotes() -> Result<(), String> {
    let laid = page(
        r#"
        q { quotes: "«" "»"; font-size: 16px; }
        q::before { content: open-quote; }
        q::after { content: close-quote; }
        "#,
        r#"<q id="q">Hi</q>"#,
    );
    let text: String = laid
        .list()
        .items
        .iter()
        .filter_map(|item| match item {
            PaintItem::Glyphs { glyphs, .. } => Some(glyphs),
            _ => None,
        })
        .flat_map(|gs| gs.iter())
        .filter_map(|g| char::from_u32(g.id))
        .collect();
    if !text.contains('«') || !text.contains('»') {
        return Err(format!("quotes 属性未生效，实际渲染字形: {text:?}"));
    }
    Ok(())
}

fn probe_cjk_counter_style() -> Result<(), String> {
    let laid = page(
        r#"ol { list-style-type: cjk-decimal; font-size: 16px; padding-left: 40px; }"#,
        r#"<ol><li>Item</li></ol>"#,
    );
    let text: String = laid
        .list()
        .items
        .iter()
        .filter_map(|item| match item {
            PaintItem::Glyphs { glyphs, .. } => Some(glyphs),
            _ => None,
        })
        .flat_map(|gs| gs.iter())
        .filter_map(|g| char::from_u32(g.id))
        .collect();
    if !text.contains('一') {
        return Err(format!("cjk-decimal 应渲染 '一'，实际渲染: {text:?}"));
    }
    Ok(())
}

fn probe_hyphens() -> Result<(), String> {
    let normal = page(
        r#"#t { width: 50px; font-size: 16px; line-height: 20px; }"#,
        r#"<div id="t" lang="en">internationalization</div>"#,
    );
    let hyphen = page(
        r#"#t { width: 50px; font-size: 16px; line-height: 20px; hyphens: auto; }"#,
        r#"<div id="t" lang="en">internationalization</div>"#,
    );
    if (normal.rect("t")[3] - hyphen.rect("t")[3]).abs() < 1.0 {
        Err("hyphens: auto 未对长英文词执行自动断字换行".into())
    } else {
        Ok(())
    }
}
