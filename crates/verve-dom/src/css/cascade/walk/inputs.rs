//! 纯视口刷新仅复用声明展开、变量替换和颜色归一化的结果。
//! 不保存节点、父节点的普通属性表或自定义属性链。长度和动画依赖仍逐次计算。

use super::{Declaration, FxHashMap, Rank, Style};
use crate::css::sheet::Rule;
use crate::css::shorthand::{expansion, longhands};
use crate::css::styler::RuleEntry;
use crate::css::values::is_plain_inherited;
use crate::css::variables::all_variable_reads;
use std::sync::{Arc, LazyLock, Weak};

pub(super) const MAX_DECLARATIONS: usize = u8::MAX as usize + 1;
const BUDGET: usize = 256 * 1024;
const MAX_GROUPS: usize = 64;
const MAX_READS: usize = 16;
const MAX_VALUE: usize = 2048;

type Group = (usize, usize, usize, usize);
type Matched<'a> = &'a [(Rank, &'a Declaration)];
type Read = (String, Option<String>);

// 同一规则可被多个选择器命中，且 !important 会把声明分成几段。
// 按相邻且完整的 Rank 分段，保留稳定排序后每个声明的原始下标（含重复）。
struct Run {
    rule: Weak<Rule>,
    rank: Rank,
    end: usize,
}

struct Rules {
    runs: Box<[Run]>,
    indices: Box<[u8]>,
}

impl Rules {
    fn capture(entries: &[RuleEntry], matched: Matched<'_>) -> Option<Self> {
        let mut runs = Vec::new();
        let mut indices = Vec::with_capacity(matched.len());
        for group in matched.chunk_by(|a, b| a.0 == b.0) {
            let rank = group[0].0;
            let entry = entries.get(rank.order.checked_sub(1)?)?;
            let declarations = &entry.rule.declarations;
            // 匹配时总是整条规则加入，单条规则的下标也必须能用 u8 表示。
            if entry.rule.starting || declarations.len() > matched.len() {
                return None;
            }
            // 地址差仅生成候选下标，必须用安全索引和指针相等确认来源。
            let base = declarations.as_ptr().addr();
            for (_, d) in group {
                let offset = std::ptr::from_ref(*d).addr().checked_sub(base)?;
                let index = offset / size_of::<Declaration>();
                if !std::ptr::eq(declarations.get(index)?, *d) {
                    return None;
                }
                indices.push(u8::try_from(index).ok()?);
            }
            runs.push(Run {
                rule: Arc::downgrade(&entry.rule),
                rank,
                end: indices.len(),
            });
        }
        Some(Self {
            runs: runs.into_boxed_slice(),
            indices: indices.into_boxed_slice(),
        })
    }

    fn matches(&self, entries: &[RuleEntry], matched: Matched<'_>) -> bool {
        if matched.len() != self.indices.len() {
            return false;
        }
        let mut start = 0;
        for run in &self.runs {
            // capture 已检查 order 非零。Weak 阻止旧分配地址被复用，读取只经当前强引用。
            let Some(entry) = entries.get(run.rank.order - 1) else {
                return false;
            };
            if run.rule.as_ptr() != Arc::as_ptr(&entry.rule) {
                return false;
            }
            for ((rank, d), &index) in matched[start..run.end]
                .iter()
                .zip(&self.indices[start..run.end])
            {
                if *rank != run.rank || !std::ptr::eq(&entry.rule.declarations[index as usize], *d)
                {
                    return false;
                }
            }
            start = run.end;
        }
        true
    }
}

struct Template {
    rules: Rules,
    inherited: Style,
    before_lengths: Style,
    shared: bool,
    inherits_font_size: bool,
    variables: Box<[Read]>,
    dark: bool,
    uses_scheme: bool,
    scan_own_math: bool,
}

pub(super) struct Replay {
    pub(super) style: Style,
    pub(super) uses_scheme: bool,
    pub(super) scan_own_math: bool,
}

#[derive(Default)]
pub(in crate::css) struct Inputs {
    pub(in crate::css) enabled: bool,
    groups: FxHashMap<Group, Template>,
    bytes: usize,
}

// 采样顺序只用于定位候选，不能代替全量比对。
fn key(matched: Matched<'_>) -> Group {
    (
        matched.len(),
        matched[0].0.order,
        matched[matched.len() / 2].0.order,
        matched[matched.len() - 1].0.order,
    )
}

impl Template {
    fn replay(&self, parent: &Style) -> Option<Style> {
        let mut font = None;
        if !self.inherited.same_inherited(parent) {
            // 除字号外所有继承值（含颜色、方向和书写模式）必须相等。
            if !self.inherits_font_size
                || self.inherited.inherited_iter().count() != parent.inherited_iter().count()
                || self
                    .inherited
                    .inherited_iter()
                    .any(|(k, v)| k != "font-size" && parent.get(k) != Some(v))
            {
                return None;
            }
            font = Some(parent.get("font-size")?);
        }
        let mut style = self.before_lengths.replace_customs(parent);
        if self.shared {
            style.use_parent_properties(parent);
        } else if let Some(size) = font {
            style.insert("font-size".into(), size.clone());
        }
        Some(style)
    }
}

// 只统计实际持有的普通属性层。子元素沿用的继承层仅计一次。
fn retained_bytes(parent: &Style, style: &Style) -> usize {
    let mut bytes = size_of::<(Group, Template)>()
        + style.own().capacity() * (size_of::<(String, String)>() + 1)
        + style
            .own()
            .iter()
            .map(|(k, v)| k.capacity() + v.capacity())
            .sum::<usize>();
    parent.visit_inherited_layer(|_, _, n| bytes += n as usize);
    if !style.shares_inherited_with(parent) {
        style.visit_inherited_layer(|_, _, n| bytes += n as usize);
    }
    bytes
}

/// 每个变量只保留一份读值，缺失也要记录，以便检测 fallback 是否失效。
fn record_read(
    name: &str,
    parent: &Style,
    variables: &mut Vec<Read>,
    bytes: &mut usize,
    remaining: usize,
) -> bool {
    if variables.iter().any(|(k, _)| k == name) {
        return true;
    }
    let value = parent.get(name);
    if variables.len() >= MAX_READS
        || value.is_some_and(|s| {
            s.len() > MAX_VALUE
                || s.contains("var(")
                || s.contains("if(")
                || crate::css::attr_fn::has_attr_call(s)
        })
    {
        return false;
    }
    *bytes += name.len() + value.map_or(0, String::len) + size_of::<Read>();
    if *bytes > remaining {
        return false;
    }
    variables.push((name.to_owned(), value.cloned()));
    true
}

// font 经 font-variant 还会再展开一层。只根据实际展开结果和继承分类
// 验证一次，遇到新的嵌套简写或非继承项就回退。
fn font_inherit_only(name: &str) -> bool {
    fn inherited(name: &str, depth: u8) -> bool {
        is_plain_inherited(name)
            && (expansion(name).is_none()
                || (depth > 0
                    && longhands(name)
                        .iter()
                        .all(|key| key == name || inherited(key, depth - 1))))
    }
    static FONT: LazyLock<bool> = LazyLock::new(|| inherited("font", 2));
    match name {
        "font" => *FONT,
        "font-family" | "font-size" | "line-height" => inherited(name, 0),
        _ => false,
    }
}

impl Inputs {
    pub(super) fn apply(
        &self,
        entries: &[RuleEntry],
        matched: Matched<'_>,
        parent: &Style,
        dark: bool,
    ) -> Option<Replay> {
        let spec = self.groups.get(&key(matched))?;
        if dark != spec.dark
            || !spec.rules.matches(entries, matched)
            || spec
                .variables
                .iter()
                .any(|(k, v)| parent.get(k) != v.as_ref())
        {
            return None;
        }
        Some(Replay {
            style: spec.replay(parent)?,
            uses_scheme: spec.uses_scheme,
            scan_own_math: spec.scan_own_math,
        })
    }

    pub(super) fn remember(
        &mut self,
        entries: &[RuleEntry],
        matched: Matched<'_>,
        parent: &Style,
        style: &mut Style,
        dark: bool,
        uses_scheme: bool,
    ) {
        if self.groups.len() >= MAX_GROUPS
            || self.bytes >= BUDGET
            || self.groups.contains_key(&key(matched))
            || style.has_explicit_inherits()
            || style.custom_key() != parent.custom_key()
        {
            return;
        }
        let remaining = BUDGET - self.bytes;
        let mut bytes = retained_bytes(parent, style) + matched.len() * size_of::<u8>();
        let mut scan = 0;
        let mut variables: Vec<Read> = Vec::new();
        let mut inherits_font_size =
            parent.contains_key("font-size") && style.get("font-size") == parent.get("font-size");
        for (_, d) in matched {
            scan += d.name.len() + d.value.len();
            // 原始 inherit 可能被后续声明覆盖，不能仅依靠最终显式继承标记。
            if bytes > remaining || scan > BUDGET || d.name.starts_with("--") || d.name == "all" {
                return;
            }
            if d.value.trim().eq_ignore_ascii_case("inherit") {
                if !font_inherit_only(&d.name) {
                    return;
                }
                // 显式继承只允许父继承表完全相等，不使用字号差异特例。
                inherits_font_size = false;
                continue;
            }
            inherits_font_size &= !matches!(d.name.as_str(), "font-size" | "font");
            // 包括未选中的 fallback 和缺失变量。if()、attr()、间接或过长的读取直接放弃。
            if !all_variable_reads(&d.value, |name| {
                record_read(name, parent, &mut variables, &mut bytes, remaining)
            }) {
                return;
            }
        }
        // 未共享继承层时，变量替换还会扫描继承来的普通声明。
        // 若其中仍有未展开的表达式，仅检查 matched 中的变量就不充分。
        let shared = style.shares_inherited_with(parent);
        if !shared
            && parent
                .inherited_iter()
                .any(|(_, value)| value.contains("var(") || value.contains("if("))
        {
            return;
        }
        let Some(rules) = Rules::capture(entries, matched) else {
            return;
        };
        bytes += rules.runs.len() * size_of::<Run>();
        if bytes > remaining {
            return;
        }
        style.share_own();
        let mut inherited = Style::new();
        inherited.use_parent_properties(parent);
        let template = Template {
            rules,
            inherited,
            before_lengths: style.replace_customs(&Style::new()),
            shared,
            inherits_font_size,
            variables: variables.into_boxed_slice(),
            dark,
            uses_scheme,
            scan_own_math: crate::css::post::needs_own_math(style),
        };
        self.groups.insert(key(matched), template);
        self.bytes += bytes;
    }
}

#[cfg(test)]
mod tests;
