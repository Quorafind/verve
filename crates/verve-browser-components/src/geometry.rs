//! 仅按可用空间计算这一帧的停靠区域。窗口变窄时不改写用户的偏好。

use super::{Component, Config, Dock};

pub const DEFAULT_SIDEBAR_WIDTH: f32 = 244.;
pub const MIN_SIDEBAR_WIDTH: f32 = 196.;
pub const MAX_SIDEBAR_WIDTH: f32 = 360.;
pub const TOP_ROW_HEIGHT: f32 = 40.;
const MIN_CENTER_WIDTH: f32 = 200.;

pub(super) fn width(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH)
    } else {
        DEFAULT_SIDEBAR_WIDTH
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Resolved {
    pub left: Option<f32>,
    pub right: Option<f32>,
    /// 只有排在首位的工具组可借用浏览器标题栏，其余行按拖放顺序渲染。
    pub top: Vec<Component>,
    pub tools: bool,
    height: f32,
}

impl Resolved {
    /// 浏览器另有 36px 的系统标题栏，画布边框和底部占 10px，尽量保留 100px 网页。
    pub fn top_extra(&self) -> f32 {
        (self.top.len() as f32 * TOP_ROW_HEIGHT).min((self.height - 146.).max(0.))
    }

    /// Electron 只占用显式启用的行，原生窗口的标题栏已在客户区外。
    pub fn electron_top_height(&self, height: f32) -> f32 {
        let rows = self.top.len() + usize::from(self.tools);
        (rows as f32 * TOP_ROW_HEIGHT).min((height - 80.).max(0.))
    }
}

impl Config {
    pub fn resolve(&self, (width_px, height): (f32, f32)) -> Resolved {
        let budget = (width_px - MIN_CENTER_WIDTH).max(0.);
        let enough = budget >= MIN_SIDEBAR_WIDTH;
        let left = self.left_open && enough && self.visible(Dock::Left).next().is_some();
        let right = self.right_open
            && enough
            && self.visible(Dock::Right).next().is_some()
            && (!left || budget >= 2. * MIN_SIDEBAR_WIDTH);
        let mut a = if left { width(self.left_width) } else { 0. };
        let mut b = if right { width(self.right_width) } else { 0. };
        if a + b > budget {
            if left && right {
                // 双侧等量让出空间，一侧到达最小宽度后由另一侧补足剩余差额。
                a = ((budget + a - b) * 0.5).clamp(MIN_SIDEBAR_WIDTH, budget - MIN_SIDEBAR_WIDTH);
                b = budget - a;
            } else {
                a = a.min(budget);
                b = b.min(budget);
            }
        }
        let mut panes = Resolved {
            left: left.then_some(a),
            right: right.then_some(b),
            height,
            ..Default::default()
        };
        for item in self.visible(Dock::Top) {
            if item == Component::Tools && panes.top.is_empty() {
                panes.tools = true;
            } else {
                panes.top.push(item);
            }
        }
        panes
    }

    pub fn electron_origin(&self, size: (f32, f32)) -> (f32, f32) {
        let panes = self.resolve(size);
        (
            panes.left.unwrap_or_default(),
            panes.electron_top_height(size.1),
        )
    }

    pub fn electron_viewport(&self, (w, h): (f32, f32)) -> (f32, f32) {
        let panes = self.resolve((w, h));
        let sides = panes.left.unwrap_or_default() + panes.right.unwrap_or_default();
        (
            (w - sides).max(0.),
            (h - panes.electron_top_height(h)).max(0.),
        )
    }
}
