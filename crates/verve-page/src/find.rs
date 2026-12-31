//! 页内查找会话。浏览器的查找栏和 Electron 的 `findInPage` 共用，结果直接高亮在页面上。

use std::sync::Arc;
use std::time::{Duration, Instant};

use verve::Runtime;
use verve_dom::{Document, NodeId, utf8_offset_to_utf16, utf16_offset_to_utf8};
use verve_layout::TextMatch;

use crate::PageLayout;

/// 页面持续变化时，两次重新查找之间至少间隔这么久。
const REFRESH: Duration = Duration::from_millis(300);
/// 查询内容来自输入框或应用，过长的内容不可能是有意输入的。
const MAX_QUERY: usize = 4_096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum FindStep {
    /// 内容改变后重新查找，尽量停在原来的位置。
    #[default]
    Update,
    Next,
    Previous,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FindRequest {
    pub query: String,
    pub match_case: bool,
    pub step: FindStep,
}

/// 查找结果。`active` 从 1 开始，没有匹配时为 0。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FindReport {
    pub active: u32,
    pub total: u32,
}

/// 一个页面当前的查找。
#[derive(Default)]
pub struct Find {
    query: String,
    match_case: bool,
    matches: Arc<[TextMatch]>,
    active: Option<usize>,
    revision: u64,
    searched: Option<Instant>,
}

impl Find {
    /// 查找并把当前匹配移入视野。新的查找从页面选区开始，没有选区时从视口顶部开始。
    pub fn search(
        &mut self,
        runtime: &mut Runtime,
        document: &Document,
        layout: &mut PageLayout,
        request: &FindRequest,
    ) -> FindReport {
        if request.query.is_empty() || request.query.len() > MAX_QUERY {
            self.clear(layout);
            return FindReport::default();
        }
        document.ensure_layout();
        let same = self.query == request.query && self.match_case == request.match_case;
        self.query.clone_from(&request.query);
        self.match_case = request.match_case;
        let searching = self.is_active();
        let before = self
            .current()
            .or_else(|| (!searching).then(|| selected(runtime, document)).flatten());
        // 继续原来的查找，或接着选中的那一处。
        let resumes = same || !searching;
        let top = before
            .filter(|_| !resumes)
            .and_then(|found| layout.engine.borrow().match_rects(&[found])[0])
            .map_or(0., |rect| rect.y);
        self.collect(layout);
        let count = self.matches.len();
        let kept = before.and_then(|found| self.near(document, &found));
        self.active = match (count, kept, request.step) {
            (0, ..) => None,
            // 原来的匹配已经消失时，紧随其后的一项就是下一项。
            (_, Some((at, exact)), FindStep::Next) if resumes => {
                Some((at + usize::from(exact)) % count)
            }
            (_, Some((at, _)), FindStep::Previous) if resumes => Some((at + count - 1) % count),
            // 继续输入时，原位置若仍然匹配就不移动。
            (_, Some((at, true)), _) => Some(at),
            (_, Some((at, _)), _) if resumes => Some(at),
            (.., step) => Some(self.first_below(layout, top, step)),
        };
        self.show(layout);
        if let Some(found) = self.current() {
            layout.reveal_match(runtime, document, &found);
        }
        self.report()
    }

    /// 距离下一次应当重新查找的时间。页面没有变化时为 `None`。
    pub fn due(&self, layout: &PageLayout) -> Option<Duration> {
        let searched = self.searched?;
        let stale = layout.engine.borrow().content_revision() != self.revision;
        stale.then(|| REFRESH.saturating_sub(searched.elapsed()))
    }

    /// 页面内容变化后更新结果，不滚动页面。结果有变化时返回新的计数。
    pub fn refresh(&mut self, document: &Document, layout: &mut PageLayout) -> Option<FindReport> {
        if self.due(layout) != Some(Duration::ZERO) {
            return None;
        }
        let before = self.report();
        let current = self.current();
        document.ensure_layout();
        self.collect(layout);
        self.active = current
            .and_then(|found| self.near(document, &found))
            .map(|(at, _)| at)
            .or_else(|| (!self.matches.is_empty()).then_some(0));
        self.show(layout);
        let report = self.report();
        (report != before).then_some(report)
    }

    /// 结束查找并移除高亮。`select` 为真时选中当前匹配，便于随后复制。
    pub fn finish(
        &mut self,
        runtime: &mut Runtime,
        document: &Document,
        layout: &mut PageLayout,
        select: bool,
    ) {
        let found = self.current().filter(|_| select);
        self.clear(layout);
        let Some(found) = found else { return };
        let ends = {
            let dom = document.dom();
            let place = |(node, byte): (NodeId, u32)| {
                dom.is_connected(node).then_some(())?;
                let text = dom.get(node)?.data()?;
                Some((node, utf8_offset_to_utf16(text, byte as usize)))
            };
            place(found.start).zip(place(found.end))
        };
        if let Some((start, end)) = ends {
            document.select_between(runtime, start, end);
        }
    }

    pub fn is_active(&self) -> bool {
        self.searched.is_some()
    }

    fn clear(&mut self, layout: &mut PageLayout) {
        *self = Self::default();
        self.show(layout);
    }

    fn collect(&mut self, layout: &PageLayout) {
        let engine = layout.engine.borrow();
        self.matches = engine.find_text(&self.query, self.match_case).into();
        self.revision = engine.content_revision();
        self.searched = Some(Instant::now());
    }

    fn show(&self, layout: &PageLayout) {
        layout
            .engine
            .borrow_mut()
            .show_matches(Arc::clone(&self.matches), self.active);
    }

    fn current(&self) -> Option<TextMatch> {
        self.matches.get(self.active?).copied()
    }

    fn report(&self) -> FindReport {
        FindReport {
            active: self.active.map_or(0, |at| at as u32 + 1),
            total: self.matches.len() as u32,
        }
    }

    /// 重新查找后，与原匹配位置相同或紧随其后的一项，以及位置是否相同。
    fn near(&self, document: &Document, found: &TextMatch) -> Option<(usize, bool)> {
        if self.matches.is_empty() {
            return None;
        }
        if let Some(at) = self.matches.iter().position(|m| m.start == found.start) {
            return Some((at, true));
        }
        let dom = document.dom();
        let (node, byte) = found.start;
        if !dom.is_connected(node) {
            let at = self.active?.min(self.matches.len() - 1);
            return Some((at, false));
        }
        let after = |m: &TextMatch| {
            let order = dom.compare_boundaries((m.start.0, 0), (node, 0));
            order.is_gt() || (m.start.0 == node && m.start.1 >= byte)
        };
        let at = self.matches.partition_point(|m| !after(m));
        Some((at % self.matches.len(), false))
    }

    /// 从视口的 `top` 处往下的第一项。向前查找时取它的上一项。
    fn first_below(&self, layout: &PageLayout, top: f32, step: FindStep) -> usize {
        let rects = layout.engine.borrow().match_rects(&self.matches);
        let below = rects
            .iter()
            .position(|rect| rect.is_some_and(|r| r.y + r.height > top.max(0.)))
            .unwrap_or(0);
        match step {
            FindStep::Previous => (below + rects.len() - 1) % rects.len(),
            _ => below,
        }
    }
}

/// 页面里选中的文字，位置以匹配的形式表示。光标和表单内的选区不算。
fn selected(runtime: &mut Runtime, document: &Document) -> Option<TextMatch> {
    let (start, end) = document.selection_boundaries(runtime)?;
    if start == end {
        return None;
    }
    let dom = document.dom();
    let place = |(node, offset): (NodeId, usize)| {
        let text = dom.get(node)?.data()?;
        Some((node, utf16_offset_to_utf8(text, offset) as u32))
    };
    Some(TextMatch {
        start: place(start)?,
        end: place(end)?,
    })
}
