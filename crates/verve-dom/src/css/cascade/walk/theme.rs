//! 大型主题通常只在断点处改动少量变量。基表保留替换后、颜色和长度
//! 处理前的变量，普通属性仍按当前环境计算，命中不依赖窗口尺寸。

use super::{Declaration, Rank, Style, Styler, css_keyword};
use crate::css::post::RootTheme;
use crate::css::variables::all_variable_reads;
use crate::fxhash::{FxHashMap, FxHashSet};

const MIN_CUSTOMS: usize = 256;
const MAX_CUSTOMS: usize = 4096;
const MAX_BYTES: usize = 512 * 1024;
const MAX_READS: usize = 8192;

type Matched<'a> = (Rank, &'a Declaration);

pub(super) enum Plan<'a> {
    Remember(Box<RootTheme>),
    Patch(Vec<Matched<'a>>),
}

pub(super) fn plan<'a>(
    matched: &[Matched<'a>],
    styler: &Styler,
    style: &mut Style,
    baseline: Option<&RootTheme>,
) -> Option<Plan<'a>> {
    if matched.len() < MIN_CUSTOMS || matched.len() > MAX_CUSTOMS * 4 {
        return None;
    }
    // 已按完整级联优先级排序。这里只处理不涉及 revert 的普通自定义属性。
    let mut winners = FxHashMap::default();
    for (_, d) in matched {
        if d.name.starts_with("--") {
            winners.insert(d.name.as_str(), d.value.as_str());
        }
    }
    if !(MIN_CUSTOMS..=MAX_CUSTOMS).contains(&winners.len())
        || styler
            .properties
            .keys()
            .any(|name| winners.contains_key(name.as_str()))
        // 注册初值若有动态读取，就不再是独立于声明图的常量。
        || style.touched().iter().any(|name| {
            style.get(name).is_some_and(|value| !all_variable_reads(value, |_| false))
        })
    {
        return None;
    }
    if let Some(base) = baseline {
        if !style.same_customs(&base.seed) || winners.len() != base.raw.len() {
            return None;
        }
        let mut pending = Vec::new();
        for (name, value) in winners {
            if base.raw.get(name)? != value {
                if css_keyword(value).is_some() || !all_variable_reads(value, |_| true) {
                    return None;
                }
                pending.push(name);
            }
        }
        // 新边必定来自已变化的原始声明，未变声明仍从旧反向图找到，
        // 包括备用值和从字面量开始的链。变化集中的环仍交给原求值器。
        let mut changed = FxHashSet::default();
        while let Some(name) = pending.pop() {
            if changed.insert(name)
                && let Some(readers) = base.readers.get(name)
            {
                pending.extend(readers.iter().map(String::as_str));
            }
        }
        if changed.len() > base.raw.len() / 2 {
            return None;
        }
        let patch = matched
            .iter()
            .copied()
            .filter(|(_, d)| !d.name.starts_with("--") || changed.contains(d.name.as_str()))
            .collect();
        *style = style.replace_customs(&base.resolved);
        return Some(Plan::Patch(patch));
    }

    build_baseline(style, winners).map(Plan::Remember)
}

/// 首次构建时同时限制变量文本和反向依赖图的大小。
fn build_baseline(style: &Style, winners: FxHashMap<&str, &str>) -> Option<Box<RootTheme>> {
    let mut theme = RootTheme {
        seed: Style::new().replace_customs(style),
        resolved: Style::new(),
        raw: FxHashMap::default(),
        readers: FxHashMap::default(),
    };
    let mut budget = MAX_BYTES;
    for name in style.touched() {
        budget = budget.checked_sub(name.len() + style.get(name).map_or(0, String::len))?;
    }
    let mut edges = 0;
    for (name, value) in winners {
        budget = budget.checked_sub(name.len() + value.len())?;
        if css_keyword(value).is_some()
            || !all_variable_reads(value, |dependency| {
                edges += 1;
                let Some(left) = budget.checked_sub(name.len() + dependency.len()) else {
                    return false;
                };
                budget = left;
                theme
                    .readers
                    .entry(dependency.to_owned())
                    .or_default()
                    .push(name.to_owned());
                edges <= MAX_READS
            })
        {
            return None;
        }
        theme.raw.insert(name.to_owned(), value.to_owned());
    }
    Some(Box::new(theme))
}

pub(super) fn finish(mut theme: Box<RootTheme>, style: &Style) -> Option<Box<RootTheme>> {
    let mut budget = MAX_BYTES;
    for name in theme.raw.keys() {
        if let Some(value) = style.get(name) {
            budget = budget.checked_sub(value.len())?;
            // 颜色后处理只遍历 touched，不能跳过随普通 color 变化的值。
            if name.ends_with("-color") && value.eq_ignore_ascii_case("currentcolor") {
                return None;
            }
        }
    }
    theme.resolved = Style::new().replace_customs(style);
    Some(theme)
}
