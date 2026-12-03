//! HTML5 `<video>`/`<audio>` 能力协商、`<source>` 多源选择、`autoplay` 策略与 `TimeRanges` 规范化。

use std::sync::Arc;

use url::Url;

use crate::dom::{Dom, Namespace, NodeId};

/// `HTMLMediaElement.canPlayType(mime)` 的三态返回值。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CanPlay {
    #[default]
    No,
    Maybe,
    Probably,
}

impl CanPlay {
    /// HTML 规范定义的返回字符串：`""` / `"maybe"` / `"probably"`。
    pub fn as_str(self) -> &'static str {
        match self {
            CanPlay::No => "",
            CanPlay::Maybe => "maybe",
            CanPlay::Probably => "probably",
        }
    }
}

/// 同步 MIME 能力查询回调（由宿主注入，供 `canPlayType()` 与 `<source>` 选源即时读取）。
pub type MediaTypeCheck = Arc<dyn Fn(&str) -> CanPlay + Send + Sync>;

/// 自动播放策略（浏览器端与 Electron 端可各自配置默认值）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AutoplayPolicy {
    /// 允许所有带 `autoplay` 属性的媒体自动播放（对齐 Electron 默认 `no-user-gesture-required`）。
    AllowAll,
    /// 允许静音媒体（`muted` / `defaultMuted`）或已有用户粘性激活后的媒体自动播放（现代浏览器默认）。
    #[default]
    AllowMuted,
    /// 仅在已有用户粘性激活后允许自动播放。
    UserGestureRequired,
}

impl AutoplayPolicy {
    /// 在给定静音状态与页面粘性激活状态下，是否允许执行自动播放。
    pub(crate) fn allows(self, muted: bool, user_activated: bool) -> bool {
        match self {
            AutoplayPolicy::AllowAll => true,
            AutoplayPolicy::AllowMuted => muted || user_activated,
            AutoplayPolicy::UserGestureRequired => user_activated,
        }
    }
}

/// 媒体元素当前的源声明快照：用于判断 `src` 或 `<source>` 子元素是否发生实质变更。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum SourceSignature {
    #[default]
    None,
    /// 元素自身声明了 `src` 属性（包含空串 `""`）。
    Attr(String),
    /// 无 `src` 属性时，按文档顺序收集的所有 HTML `<source>` 直接子元素的 `(src, type)`。
    Children(Vec<(Option<String>, Option<String>)>),
}

/// 一个待加载的候选源。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceCandidate {
    /// 归属的 `<source>` 节点；来自媒体元素自身 `src` 属性时为 `None`。
    pub source_node: Option<NodeId>,
    /// 已相对文档基址解析的 URL（无法解析时保留原文交给宿主报错）。
    pub url: String,
}

/// 候选解析结果。
pub(crate) struct ResolvedSources {
    pub signature: SourceSignature,
    /// 元素自身是否存在 `src` 属性。
    pub from_attr: bool,
    /// 排在前面的、通过 `type` 预筛的有效候选列表。
    pub candidates: Vec<SourceCandidate>,
    /// 因 `type` 不受支持被算法直接跳过的 `<source>` 节点（按 HTML 规范需在其上触发 `error`）。
    pub rejected_sources: Vec<NodeId>,
}

/// 解析媒体节点的候选源列表（HTML Living Standard §4.8.11.5 资源选择算法核心）。
pub(crate) fn collect_sources(
    dom: &Dom,
    base_url: &Url,
    node: NodeId,
    can_play: impl Fn(&str) -> CanPlay,
) -> ResolvedSources {
    if let Some(attr) = dom.get_attr(node, "src") {
        let mut candidates = Vec::new();
        if !attr.is_empty() {
            candidates.push(SourceCandidate {
                source_node: None,
                url: resolve_url(base_url, &attr),
            });
        }
        return ResolvedSources {
            signature: SourceSignature::Attr(attr),
            from_attr: true,
            candidates,
            rejected_sources: Vec::new(),
        };
    }

    let mut sig_children = Vec::new();
    let mut candidates = Vec::new();
    let mut rejected_sources = Vec::new();
    for &child in dom.children(node) {
        let Some(child_node) = dom.get(child) else {
            continue;
        };
        if child_node.namespace != Namespace::Html || child_node.tag() != Some("source") {
            continue;
        }
        let src = child_node.attr("src").map(str::to_owned);
        let mime = child_node.attr("type").map(str::to_owned);
        sig_children.push((src.clone(), mime.clone()));
        let Some(src) = src.filter(|s| !s.is_empty()) else {
            rejected_sources.push(child);
            continue;
        };
        if let Some(mime) = mime.as_deref().map(str::trim).filter(|m| !m.is_empty())
            && can_play(mime) == CanPlay::No
        {
            rejected_sources.push(child);
            continue;
        }
        candidates.push(SourceCandidate {
            source_node: Some(child),
            url: resolve_url(base_url, &src),
        });
    }

    let signature = if sig_children.is_empty() {
        SourceSignature::None
    } else {
        SourceSignature::Children(sig_children)
    };
    ResolvedSources {
        signature,
        from_attr: false,
        candidates,
        rejected_sources,
    }
}

/// 读取当前 DOM 上的源声明签名（不执行 `can_play` 查询），供 `media::sync` 判重。
pub(crate) fn source_signature(dom: &Dom, node: NodeId) -> SourceSignature {
    if let Some(attr) = dom.get_attr(node, "src") {
        return SourceSignature::Attr(attr);
    }
    let mut children = Vec::new();
    for &child in dom.children(node) {
        let Some(child_node) = dom.get(child) else {
            continue;
        };
        if child_node.namespace == Namespace::Html && child_node.tag() == Some("source") {
            children.push((
                child_node.attr("src").map(str::to_owned),
                child_node.attr("type").map(str::to_owned),
            ));
        }
    }
    if children.is_empty() {
        SourceSignature::None
    } else {
        SourceSignature::Children(children)
    }
}

fn resolve_url(base_url: &Url, raw: &str) -> String {
    base_url
        .join(raw)
        .map(String::from)
        .unwrap_or_else(|_| raw.to_owned())
}

/// 规范化时间区间列表：校验有限非负且 `start <= end`，按起点排序并合并重叠/相邻区间。
pub(crate) fn normalize_ranges(ranges: &[(f64, f64)]) -> Option<Vec<(f64, f64)>> {
    let mut cleaned = Vec::with_capacity(ranges.len());
    for &(start, end) in ranges {
        if !start.is_finite() || !end.is_finite() || start < 0. || end < start {
            return None;
        }
        cleaned.push((start, end));
    }
    cleaned.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(cleaned.len());
    for (start, end) in cleaned {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    Some(merged)
}

/// 将一段播放推进 `[from, to]` 合并进已播放区间集合。
pub(crate) fn merge_played_span(played: &mut Vec<(f64, f64)>, from: f64, to: f64) {
    if !from.is_finite() || !to.is_finite() || from < 0. || to <= from {
        return;
    }
    played.push((from, to));
    if let Some(normalized) = normalize_ranges(played) {
        *played = normalized;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_merges_overlapping_ranges() {
        let got = normalize_ranges(&[(5., 8.), (0., 3.), (2., 5.5), (10., 12.)]).expect("valid");
        assert_eq!(got, vec![(0., 8.), (10., 12.)]);
        assert!(normalize_ranges(&[(-1., 2.)]).is_none());
        assert!(normalize_ranges(&[(3., 1.)]).is_none());
        assert!(normalize_ranges(&[(0., f64::NAN)]).is_none());
    }

    #[test]
    fn autoplay_policy_matrix() {
        assert!(AutoplayPolicy::AllowAll.allows(false, false));
        assert!(!AutoplayPolicy::AllowMuted.allows(false, false));
        assert!(AutoplayPolicy::AllowMuted.allows(true, false));
        assert!(AutoplayPolicy::AllowMuted.allows(false, true));
        assert!(!AutoplayPolicy::UserGestureRequired.allows(true, false));
        assert!(AutoplayPolicy::UserGestureRequired.allows(false, true));
    }
}
