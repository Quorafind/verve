//! CSS 特性矩阵探针框架与 8 大类聚合报告。

mod box_visual;
mod cascade;
mod layout_modes;
mod positioning;
mod selectors;
mod text_lists;
mod transform_anim;
mod values;

use std::fmt::Write as _;

use crate::common::{Laid, lay_out};

/// 某项 CSS 特性在当前引擎中的实现状态。
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// 完整达到本探针的 W3C/Chromium 标准断言；若失败直接判测试失败（防回归）。
    Supported,
    /// 仅在 Cascade/解析侧保留值或仅覆盖部分子集，在布局/绘制/边缘语义上未达标。
    Partial,
    /// 尚未实现；探针编写标准期望，用于追踪缺口并在未来落地时自动提醒升级状态。
    Unsupported,
}

/// CSS 特性 8 大评估类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Selectors,
    Cascade,
    Values,
    BoxVisual,
    Positioning,
    LayoutModes,
    TextLists,
    TransformAnim,
}

impl Category {
    pub const ALL: [Self; 8] = [
        Self::Selectors,
        Self::Cascade,
        Self::Values,
        Self::BoxVisual,
        Self::Positioning,
        Self::LayoutModes,
        Self::TextLists,
        Self::TransformAnim,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Selectors => "1. 选择器与伪类/伪元素",
            Self::Cascade => "2. At-rules、级联与变量",
            Self::Values => "3. 值、单位与函数",
            Self::BoxVisual => "4. 盒模型、背景与视觉特效",
            Self::Positioning => "5. 定位、浮动与层叠",
            Self::LayoutModes => "6. 现代布局模式",
            Self::TextLists => "7. 文本、行内排版与列表",
            Self::TransformAnim => "8. 变换、过渡与动画",
        }
    }
}

/// 单项 CSS 特性探针定义。
pub struct Probe {
    pub category: Category,
    pub id: &'static str,
    pub name: &'static str,
    pub expected: Status,
    pub gap: &'static str,
    pub run: fn() -> Result<(), String>,
}

/// 某条探针的执行结果。
struct ProbeOutcome {
    probe: &'static Probe,
    result: Result<(), String>,
}

pub fn probes_for(category: Category) -> &'static [Probe] {
    match category {
        Category::Selectors => selectors::PROBES,
        Category::Cascade => cascade::PROBES,
        Category::Values => values::PROBES,
        Category::BoxVisual => box_visual::PROBES,
        Category::Positioning => positioning::PROBES,
        Category::LayoutModes => layout_modes::PROBES,
        Category::TextLists => text_lists::PROBES,
        Category::TransformAnim => transform_anim::PROBES,
    }
}

/// 运行单个大类的所有探针并执行双向防漂移校验。
pub fn run_category(category: Category) {
    let outcomes = execute(probes_for(category));
    assert_outcomes(&outcomes);
}

/// 运行全量 8 大类探针，打印汇总覆盖率表与未实现/部分实现缺口清单，并校验防回归/防漂移。
pub fn run_full_report() {
    let mut all = Vec::new();
    for category in Category::ALL {
        all.extend(execute(probes_for(category)));
    }
    print!("{}", format_report(&all));
    assert_outcomes(&all);
}

fn execute(probes: &'static [Probe]) -> Vec<ProbeOutcome> {
    probes
        .iter()
        .map(|probe| ProbeOutcome {
            probe,
            result: (probe.run)(),
        })
        .collect()
}

fn assert_outcomes(outcomes: &[ProbeOutcome]) {
    let mut regressions = Vec::new();
    let mut upgrades = Vec::new();

    for item in outcomes {
        match (item.probe.expected, &item.result) {
            (Status::Supported, Err(err)) => regressions.push(format!(
                "[REGRESSION] {} ({}): {err}",
                item.probe.id, item.probe.name
            )),
            (Status::Partial | Status::Unsupported, Ok(())) => upgrades.push(format!(
                "[UPGRADED] {} ({}) 已通过标准探针，请将其状态更新为 Status::Supported",
                item.probe.id, item.probe.name
            )),
            _ => {}
        }
    }

    assert!(
        regressions.is_empty() && upgrades.is_empty(),
        "CSS 特性矩阵检测到回归或已升级项:\n{}{}",
        regressions.join("\n"),
        if upgrades.is_empty() {
            String::new()
        } else {
            format!("\n{}", upgrades.join("\n"))
        }
    );
}

fn format_report(outcomes: &[ProbeOutcome]) -> String {
    let mut out = String::from("\n================ Verve CSS 特性覆盖度报告 ================\n");
    let (mut tot_s, mut tot_p, mut tot_u) = (0usize, 0usize, 0usize);

    for category in Category::ALL {
        let mut s = 0usize;
        let mut p = 0usize;
        let mut u = 0usize;
        for item in outcomes.iter().filter(|o| o.probe.category == category) {
            match item.probe.expected {
                Status::Supported => s += 1,
                Status::Partial => p += 1,
                Status::Unsupported => u += 1,
            }
        }
        tot_s += s;
        tot_p += p;
        tot_u += u;
        let total = s + p + u;
        let pct = (s * 100).checked_div(total).unwrap_or(0);
        let _ = writeln!(
            out,
            "{} | 已支持 {:>2} | 部分 {:>2} | 未实现 {:>2} | 完整覆盖率 {:>3}%",
            pad_cjk(category.label(), 28),
            s,
            p,
            u,
            pct
        );
    }

    let grand = tot_s + tot_p + tot_u;
    let grand_pct = (tot_s * 100).checked_div(grand).unwrap_or(0);
    let summary = format!("总计 ({grand} 项核心探针)");
    let _ = writeln!(
        out,
        "------------------------------------------------------------------------------\n{} | 已支持 {tot_s:>2} | 部分 {tot_p:>2} | 未实现 {tot_u:>2} | 完整覆盖率 {grand_pct:>3}%\n",
        pad_cjk(&summary, 28)
    );

    out.push_str("--- 缺口清单（部分支持 / 未实现）---\n");
    for item in outcomes {
        if item.probe.expected == Status::Supported {
            continue;
        }
        let tag = match item.probe.expected {
            Status::Partial => "PARTIAL    ",
            Status::Unsupported => "UNSUPPORTED",
            Status::Supported => unreachable!(),
        };
        let detail = item
            .result
            .as_ref()
            .err()
            .map_or("PASSED (可升级)", String::as_str);
        let _ = writeln!(
            out,
            "[{tag}] {:<36} {} — {} (实测: {detail})",
            item.probe.id, item.probe.name, item.probe.gap
        );
    }
    out.push_str("==========================================================\n");
    out
}

fn pad_cjk(text: &str, target_cols: usize) -> String {
    let cols: usize = text.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
    format!("{text}{}", " ".repeat(target_cols.saturating_sub(cols)))
}

/// 构建带 `<style>` 与正文的 800×600 页面并完成排版。
pub fn page(css: &str, body: &str) -> Laid {
    let html = format!("<style>html,body{{margin:0;padding:0;}}{css}</style>{body}");
    lay_out(&html, "")
}

/// 构建带 `<style>`、正文与初始化脚本的 800×600 页面并完成排版。
pub fn page_with_script(css: &str, body: &str, script: &str) -> Laid {
    let html = format!("<style>html,body{{margin:0;padding:0;}}{css}</style>{body}");
    lay_out(&html, script)
}

/// 读取元素 `id` 的计算样式属性（经 JS `getComputedStyle`）。
pub fn computed(laid: &mut Laid, id: &str, prop: &str) -> Result<String, String> {
    let expr = format!(
        "getComputedStyle(document.getElementById({id:?})).getPropertyValue({prop:?}).trim()"
    );
    let val = laid
        .runtime
        .eval(&expr)
        .map_err(|err| format!("eval failed: {err}"))?;
    verve::native::text_of(&val, laid.runtime.context()).map_err(|err| format!("text_of: {err}"))
}

/// 推进动画时钟到 `now_ms` 并重新布局。
pub fn advance_frame(laid: &mut Laid, now_ms: f64) {
    laid.document.frame(&mut laid.runtime, now_ms);
    let update = laid.document.update();
    laid.engine.update(&update.snapshot, &update.changes);
    laid.snapshot = update.snapshot;
}

/// 校验浮点数近似相等（默认容差 0.5px）。
pub fn check_near(label: &str, got: f32, want: f32) -> Result<(), String> {
    if (got - want).abs() <= 0.5 {
        Ok(())
    } else {
        Err(format!("{label}: got {got:.2}, want {want:.2}"))
    }
}

/// 校验 `[x, y, w, h]` 盒矩形近似相等。
pub fn check_rect(laid: &Laid, id: &str, want: [f32; 4]) -> Result<(), String> {
    let got = laid.rect(id);
    if got.iter().zip(want).all(|(a, b)| (a - b).abs() <= 0.5) {
        Ok(())
    } else {
        Err(format!("{id} rect: got {got:?}, want {want:?}"))
    }
}
