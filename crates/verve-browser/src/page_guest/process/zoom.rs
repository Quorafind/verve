//! 页面缩放。宿主始终使用窗口坐标，缩放只存在于子进程和帧的边界上。
//! 页面按 `窗口尺寸 ÷ 比例` 布局、按 `像素比 × 比例` 绘制，物理像素数保持不变。

use serde::{Deserialize, Serialize};
use verve_dom::{Pointer, Rect};
use verve_page::{DragInput, PageInput};

use super::super::{TabEvent, job::Job};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Zoom {
    pub factor: f32,
    /// 窗口里的页面尺寸，单位为窗口逻辑像素。
    pub window: (f32, f32),
    /// 窗口的像素比。
    pub density: f32,
}

impl Zoom {
    /// 对端传来的比例要在合理范围内。NaN 和无穷大也不会通过。
    pub fn valid(factor: f32) -> bool {
        (0.1..=10.).contains(&factor)
    }

    pub fn is_valid(&self) -> bool {
        Self::valid(self.factor)
            && [self.window.0, self.window.1, self.density]
                .into_iter()
                .all(|v| v.is_finite() && v > 0.)
    }

    /// 页面看到的视口尺寸。很宽的窗口缩到很小时不超过一帧允许的边长。
    pub fn viewport(&self) -> (f32, f32) {
        let side = |v: f32| (v / self.factor).min(super::frame::MAX_VIEWPORT);
        (side(self.window.0), side(self.window.1))
    }

    /// 页面看到的像素比，也是栅格化的倍率。
    pub fn scale(&self) -> f32 {
        self.density * self.factor
    }

    /// 布局为 `viewport` 的页面在窗口里占多大。与当前尺寸相同时直接取窗口尺寸，
    /// 避免先除后乘的误差让宿主以为尺寸还没更新。
    pub fn window_of(&self, viewport: (f32, f32)) -> (f32, f32) {
        if viewport == self.viewport() {
            self.window
        } else {
            (viewport.0 * self.factor, viewport.1 * self.factor)
        }
    }

    pub fn input(&self) -> PageInput {
        let (width, height) = self.viewport();
        PageInput::Viewport {
            width,
            height,
            scale: self.scale(),
        }
    }

    /// 把输入里的窗口坐标换成页面坐标。视口改用 [`Self::input`]。
    pub fn enter_input(&self, input: &mut PageInput) {
        if self.factor == 1. {
            return;
        }
        let by = 1. / self.factor;
        let point = |p: &mut Pointer| {
            p.x *= by;
            p.y *= by;
        };
        match input {
            PageInput::Pointer { pointer, .. } => point(pointer),
            PageInput::Wheel {
                pointer, dx, dy, ..
            } => {
                point(pointer);
                *dx *= by;
                *dy *= by;
            }
            PageInput::Drag(
                DragInput::Enter { pointer, .. }
                | DragInput::Over { pointer }
                | DragInput::Drop { pointer, .. },
            ) => point(pointer),
            _ => {}
        }
    }

    /// 把命令里的窗口坐标换成页面坐标。
    pub(super) fn enter(&self, job: &mut Job) {
        if self.factor == 1. {
            return;
        }
        let by = 1. / self.factor;
        match job {
            Job::Input(input) => self.enter_input(input),
            Job::Edit(params, _) => {
                params.x *= by;
                params.y *= by;
            }
            Job::PickBoost { point: [x, y], .. } => {
                *x *= by;
                *y *= by;
            }
            #[cfg(all(feature = "devtools", feature = "gpui"))]
            Job::ControlClick { point: [x, y], .. } => {
                *x *= by;
                *y *= by;
            }
            _ => {}
        }
    }

    /// 把事件里的页面坐标换成窗口坐标。
    pub(super) fn leave(&self, events: &mut [TabEvent]) {
        for event in events {
            if let TabEvent::ContextMenu(params) = event {
                params.x *= self.factor;
                params.y *= self.factor;
            }
        }
    }
}

pub(super) fn grown(rect: Rect, by: f32) -> Rect {
    if by == 1. {
        return rect;
    }
    Rect::new(rect.x * by, rect.y * by, rect.width * by, rect.height * by)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_and_events_cross_the_boundary_in_opposite_directions() {
        let zoom = Zoom {
            factor: 1.1,
            window: (938., 754.),
            density: 2.,
        };
        // 1.1 倍下先除后乘会差一个末位，窗口尺寸仍要原样返回。
        assert_eq!(zoom.window_of(zoom.viewport()), zoom.window);
        let double = Zoom { factor: 2., ..zoom };
        let mut wheel = Job::Input(PageInput::Wheel {
            pointer: Pointer {
                x: 300.,
                y: 80.,
                ..Default::default()
            },
            dx: 0.,
            dy: 120.,
            target: None,
            smooth: None,
        });
        double.enter(&mut wheel);
        let Job::Input(PageInput::Wheel { pointer, dy, .. }) = wheel else {
            unreachable!()
        };
        assert_eq!((pointer.x, pointer.y, dy), (150., 40., 60.));
        let mut events = [TabEvent::ContextMenu(Box::new(
            verve_page::ContextMenuParams {
                x: 150.,
                y: 40.,
                ..Default::default()
            },
        ))];
        double.leave(&mut events);
        let [TabEvent::ContextMenu(params)] = &events else {
            unreachable!()
        };
        assert_eq!((params.x, params.y), (300., 80.));
        // 5K 屏上缩到 25%，页面视口仍在一帧允许的范围内，窗口尺寸照常返回。
        let wide = Zoom {
            factor: 0.25,
            window: (5120., 1300.),
            density: 1.,
        };
        assert_eq!(wide.viewport(), (16_384., 5200.));
        assert_eq!(wide.window_of(wide.viewport()), wide.window);
        assert!(![0., -1., 11., f32::NAN].into_iter().any(Zoom::valid));
    }
}
