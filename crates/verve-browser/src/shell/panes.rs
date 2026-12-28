//! 分屏、Peek 与空间手势。所有尺寸和输入增量使用逻辑像素。

use std::time::{Duration, Instant};

use super::layout::CONTENT_RADIUS;
use super::tabs::{TabInfo, Tabs};
use crate::workspace::{Pane, Split, Tier};

pub const PEEK_HEADER: f32 = 42.;
pub const PEEK_INSET: f32 = 7.;
pub const PEEK_RADIUS: f32 = 16.;
pub const PEEK_CONTENT_RADIUS: f32 = PEEK_RADIUS - PEEK_INSET - 1.;

/// Peek 覆盖整个窗口，卡片尺寸不受当前侧栏或分屏比例影响。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeekLayout {
    pub card: (f32, f32),
    pub viewport: (f32, f32),
}

impl PeekLayout {
    pub fn new((width, height): (f32, f32)) -> Self {
        let w = (width * 0.82).min(1080.).round();
        let h = (height * 0.84).round();
        Self {
            card: (w, h),
            viewport: (
                (w - 2. - 2. * PEEK_INSET).max(0.),
                (h - PEEK_HEADER - 2. - PEEK_INSET).max(0.),
            ),
        }
    }
}

impl<T: TabInfo> Tabs<'_, T> {
    /// 返回从左到右的标签索引及页面视口，最后一项可能为覆盖底层页面的 Peek。
    /// `window` 是整窗尺寸，`content` 已扣除窗口装饰、侧栏和调试面板。
    pub fn pane_viewports(
        &self,
        window: (f32, f32),
        content: (f32, f32),
        scale: f32,
    ) -> Vec<(usize, (f32, f32))> {
        if !self.tab_in_scope(self.active) {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(Split::LIMIT + 1);
        let parent = self.peek_parent().filter(|_| !self.fullscreen);
        if self.split_active() {
            let split = &self.workspace.current().split;
            let mut edge = 0.;
            for (at, pane) in split.panes.iter().enumerate() {
                if let Some(index) = self.tab_index(pane.id).filter(|&i| self.tab_in_scope(i)) {
                    let next = split.edge(at, content.0, scale);
                    out.push((index, ((next - edge).max(1.), content.1)));
                    edge = next + Split::GAP;
                }
            }
        } else if let Some(id) = parent {
            // 父标签可能已经关闭或切换了 Profile，不能用 Peek 自身再充当底层页面。
            if let Some(index) = self.tab_index(id).filter(|&i| self.tab_in_scope(i)) {
                out.push((index, content));
            }
        } else {
            out.push((self.active, content));
        }
        if parent.is_some() {
            out.push((self.active, PeekLayout::new(window).viewport));
        }
        out
    }

    /// 分屏直接铺满网页区，首尾窗格沿外框裁切，内部分隔线保持直角。
    /// 半径顺序为左上、右上、右下、左下。
    pub fn page_corners(&self, index: usize) -> [f32; 4] {
        if self.fullscreen {
            return [0.; 4];
        }
        let Some(tab) = self.tabs.get(index).map(TabInfo::meta) else {
            return [0.; 4];
        };
        if matches!(tab.tier, Tier::Peek { .. }) {
            return [0., 0., PEEK_CONTENT_RADIUS, PEEK_CONTENT_RADIUS];
        }
        if self.split_active() {
            let panes = &self.workspace.current().split.panes;
            let radius = |p: Option<&Pane>| {
                if p.is_some_and(|p| p.id == tab.id) {
                    CONTENT_RADIUS
                } else {
                    0.
                }
            };
            let left = radius(panes.first());
            let right = radius(panes.last());
            return [left, right, right, left];
        }
        [CONTENT_RADIUS; 4]
    }
}

/// 视图边缘各自取整时允许相差一个设备像素，但页面必须已经发布目标布局。
pub fn layout_ready(
    requested: (f32, f32),
    published: Option<(f32, f32)>,
    painted: (f32, f32),
    scale: f32,
) -> bool {
    scale > 0.
        && published == Some(requested)
        && (painted.0 - requested.0).abs() * scale <= 1.001
        && (painted.1 - requested.1).abs() * scale <= 1.001
}

/// 像素滚动手势。宿主在手势开始或取消时调用 `reset`，行滚动不参与。
#[derive(Default)]
pub struct Swipe {
    last: Option<Instant>,
    distance: f32,
    taken: bool,
}

impl Swipe {
    /// 只拦截明显横向的滚动，其余继续传给网页。
    pub fn horizontal_delta(x: f32, y: f32) -> Option<f32> {
        (x.is_finite() && x.abs() > y.abs() * 2.).then_some(x)
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// 返回相邻空间的方向（无切换为 0），一次手势和随后的惯性只能切换一次。
    pub fn push(&mut self, x: f32, now: Instant) -> i32 {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) > Duration::from_millis(300))
        {
            self.reset();
        }
        self.last = Some(now);
        if self.taken || !x.is_finite() {
            return 0;
        }
        self.distance += x;
        if self.distance.abs() >= 70. {
            self.taken = true;
            if self.distance < 0. { 1 } else { -1 }
        } else {
            0
        }
    }
}

/// 拖动仅更新分屏预览，宿主在结束后再提交页面视口。
pub struct PaneDrag {
    at: usize,
    original: Split,
    grab: f32,
    pointer: f32,
    dirty: bool,
    double_click: Option<f32>,
}

impl PaneDrag {
    /// `at` 是分隔线左侧的栏号，`pointer` 从整个页面内容区左侧算起。
    pub fn begin(
        split: &Split,
        at: usize,
        width: f32,
        scale: f32,
        pointer: f32,
        double: bool,
    ) -> Option<Self> {
        if at >= split.panes.len().saturating_sub(1)
            || !pointer.is_finite()
            || !width.is_finite()
            || !scale.is_finite()
            || scale <= 0.
        {
            return None;
        }
        Some(Self {
            at,
            original: split.clone(),
            grab: pointer - split.edge(at, width, scale),
            pointer,
            dirty: false,
            double_click: double.then_some(pointer),
        })
    }

    pub fn divider(&self) -> usize {
        self.at
    }

    /// 拖动期间持久化此值，避免将尚未确认的临时尺寸写盘。
    pub fn original(&self) -> &Split {
        &self.original
    }

    /// 返回是否需要请求重绘。单帧内多次移动最多触发一次刷新，不分配、不通知网页。
    pub fn sample(&mut self, pointer: f32) -> bool {
        if !pointer.is_finite() || (pointer - self.pointer).abs() < 0.25 {
            return false;
        }
        self.pointer = pointer;
        // 快速回拖也会收到双击计数。只有在原地松开才执行等分。
        if let Some(start) = self.double_click {
            if (pointer - start).abs() < 3. {
                return false;
            }
            self.double_click = None;
        }
        !std::mem::replace(&mut self.dirty, true)
    }

    pub fn apply(&mut self, split: &mut Split, width: f32) {
        if std::mem::take(&mut self.dirty) {
            split.resize(self.at, self.pointer - self.grab, width);
        }
    }

    /// 松开时的坐标可能比最后一帧更新。失去捕获时传 None，仅应用已收到的移动。
    pub fn finish(mut self, split: &mut Split, width: f32, pointer: Option<f32>) {
        if let Some(x) = pointer.filter(|x| x.is_finite()) {
            self.sample(x);
            if self.double_click.is_some() {
                split.balance();
                return;
            }
        }
        self.apply(split, width);
    }

    pub fn cancel(self, split: &mut Split) {
        *split = self.original;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::tabs::TabMeta;
    use crate::workspace::Workspace;

    #[test]
    fn peek_uses_the_window_while_split_panes_share_the_content_area() {
        let mut workspace = Workspace::default();
        assert!(workspace.current_mut().split.insert(7, 9, false));
        let tab = |id, tier| TabMeta {
            id,
            space: workspace.active,
            profile: workspace.current().profile,
            tier,
            last_seen: 0,
        };
        let tabs = [
            tab(7, Tier::Today),
            tab(9, Tier::Today),
            tab(10, Tier::Peek { parent: 9 }),
        ];
        let mut scope = Tabs {
            workspace: &workspace,
            tabs: &tabs,
            active: 2,
            fullscreen: false,
        };
        let window = (1600., 900.);
        let content = (1008., 700.);
        let viewports = scope.pane_viewports(window, content, 1.25);
        assert_eq!(viewports.len(), 3);
        assert_eq!(viewports[0], (0, (500.8, content.1)));
        assert_eq!(viewports[1], (1, (1008. - 500.8 - Split::GAP, content.1)));
        assert_eq!(viewports[2], (2, (1064., 705.)));
        assert_eq!(
            scope.page_corners(0),
            [CONTENT_RADIUS, 0., 0., CONTENT_RADIUS]
        );
        assert_eq!(
            scope.page_corners(1),
            [0., CONTENT_RADIUS, CONTENT_RADIUS, 0.]
        );
        assert_eq!(scope.page_corners(2), [0., 0., 8., 8.]);

        scope.fullscreen = true;
        assert_eq!(scope.pane_viewports(window, window, 1.25), [(2, window)]);
        assert_eq!(scope.page_corners(2), [0.; 4]);
    }

    #[test]
    fn a_stale_parent_never_receives_a_viewport_or_duplicates_the_preview() {
        let workspace = Workspace::default();
        let peek = TabMeta {
            id: 8,
            space: workspace.active,
            profile: workspace.current().profile,
            tier: Tier::Peek { parent: 7 },
            last_seen: 0,
        };
        let tabs = [
            peek,
            TabMeta {
                id: 7,
                profile: peek.profile + 1,
                tier: Tier::Today,
                ..peek
            },
        ];
        let mut scope = Tabs {
            workspace: &workspace,
            tabs: &tabs,
            active: 0,
            fullscreen: false,
        };
        let window = (800., 600.);
        let content = (500., 550.);
        assert_eq!(
            scope.pane_viewports(window, content, 1.),
            [(0, (640., 453.))]
        );
        scope.tabs = &tabs[..1];
        assert_eq!(
            scope.pane_viewports(window, content, 1.),
            [(0, (640., 453.))]
        );
        scope.active = scope.tabs.len();
        assert!(scope.pane_viewports(window, content, 1.).is_empty());
        assert_eq!(PeekLayout::new((0., 0.)).viewport, (0., 0.));
    }

    #[test]
    fn motion_coalesces_and_uses_the_last_sample_even_on_immediate_release() {
        let mut split = Split::default();
        assert!(split.insert(7, 9, false));
        let mut drag = PaneDrag::begin(&split, 0, 1007., 1., 503., false).expect("divider");
        let notifications = (1..=400)
            .filter(|i| drag.sample(503. + *i as f32 / 2.))
            .count();
        assert_eq!(notifications, 1);
        drag.apply(&mut split, 1007.);
        assert_eq!(split.edge(0, 1007., 1.), 700.);
        assert!(drag.sample(400.));
        assert!(!drag.sample(310.));
        assert_eq!(drag.original().edge(0, 1007., 1.), 500.);
        drag.finish(&mut split, 1007., Some(311.));
        assert_eq!(split.edge(0, 1007., 1.), 308.);
    }

    #[test]
    fn drag_can_cancel_and_only_a_stationary_double_click_balances() {
        let mut split = Split::default();
        assert!(split.insert(7, 9, false));
        assert!(PaneDrag::begin(&split, usize::MAX, 1007., 1., 500., false).is_none());
        let mut drag = PaneDrag::begin(&split, 0, 1007., 1., 500., true).expect("divider");
        assert!(!drag.sample(f32::NAN));
        assert!(!drag.sample(502.));
        drag.finish(&mut split, 1007., Some(600.));
        assert_eq!(split.edge(0, 1007., 1.), 600.);
        let mut drag = PaneDrag::begin(&split, 0, 1007., 1., 600., false).expect("divider");
        assert!(drag.sample(300.));
        drag.apply(&mut split, 1007.);
        drag.cancel(&mut split);
        assert_eq!(split.edge(0, 1007., 1.), 600.);
        let drag = PaneDrag::begin(&split, 0, 1007., 1., 600., true).expect("divider");
        drag.finish(&mut split, 1007., Some(602.));
        assert_eq!(split.edge(0, 1007., 1.), 500.);
    }

    #[test]
    fn swipe_rejects_diagonal_scrolling_and_inertia() {
        assert_eq!(Swipe::horizontal_delta(70., -35.), None);
        assert_eq!(Swipe::horizontal_delta(70., -34.), Some(70.));
        let mut swipe = Swipe::default();
        let start = Instant::now();
        assert_eq!(swipe.push(-40., start), 0);
        assert_eq!(swipe.push(-30., start), 1);
        assert_eq!(swipe.push(-100., start + Duration::from_millis(300)), 0);
        assert_eq!(swipe.push(100., start + Duration::from_millis(601)), -1);
        swipe.reset();
        assert_eq!(swipe.push(-70., start + Duration::from_millis(602)), 1);
    }

    #[test]
    fn the_published_viewport_must_match_even_with_a_rounding_tolerance() {
        let target = (500., 300.);
        assert!(layout_ready(target, Some(target), (500.8, 300.), 1.25));
        assert!(!layout_ready(target, Some(target), (501., 300.), 1.25));
        assert!(!layout_ready(target, Some((500.8, 300.)), target, 1.25));
        assert!(!layout_ready(target, None, target, 1.25));
    }
}
