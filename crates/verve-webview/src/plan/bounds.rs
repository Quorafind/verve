//! 供窗口绘制和离线截图共用的命令组边界。查询背景时保留整组效果及原始顺序。
use verve_dom::Rect;
use verve_layout::Affine2D;

use super::{Command, Shape, paint_steps};
use crate::screenshot::filter_margin;

/// 外阴影含三倍标准差的模糊范围和两像素抗锯齿余量。
pub(crate) fn shadow_bounds(bounds: Rect, offset: [f32; 2], blur: f32, spread: f32) -> Rect {
    let reach = (blur.max(0.) * 1.5).ceil() + 2.;
    Rect::new(
        bounds.x + offset[0] - spread - reach,
        bounds.y + offset[1] - spread - reach,
        bounds.width + 2. * (spread + reach),
        bounds.height + 2. * (spread + reach),
    )
}

/// 离屏绘制给变换后的图形每边留一个逻辑像素，避免边缘被裁掉。
pub(crate) fn transform_rect(rect: Rect, m: [f32; 6]) -> Rect {
    let r = Affine2D { m }.map_rect(rect);
    Rect::new(r.x - 1., r.y - 1., r.width + 2., r.height + 2.)
}

/// 在窗口逻辑坐标下合并绘制命令的包围盒。输入应是完整的命令组。
/// 应用裁剪、滤镜外扩和变换的抗锯齿余量，没有可合并的包围盒时返回 `None`。
pub fn commands_bounds(commands: &[Command]) -> Option<Rect> {
    groups(commands).map(|(_, bounds)| bounds).reduce(|a, b| {
        let r = a.union(&b);
        Rect::new(r.x, r.y, r.width.max(0.), r.height.max(0.))
    })
}

/// 返回有包围盒的顶层命令或整组效果。没有闭合命令时最多消费剩余切片。
fn groups(commands: &[Command]) -> impl Iterator<Item = (&[Command], Rect)> {
    paint_steps(commands).filter_map(|step| {
        let command = &step.commands[0];
        let bounds = match &command.shape {
            Shape::MaskBegin(mask) => mask.bounds,
            Shape::FilterBegin { bounds, filters } => {
                let m = filter_margin(filters);
                Rect::new(
                    bounds.x - m,
                    bounds.y - m,
                    bounds.width + 2. * m,
                    bounds.height + 2. * m,
                )
            }
            Shape::TransformBegin(matrix) => {
                transform_rect(commands_bounds(step.inner())?, *matrix)
            }
            Shape::BlendBegin(_) | Shape::OpacityBegin(_) => commands_bounds(step.inner())?,
            Shape::TextClipBegin(plan) => plan.bounds,
            Shape::RoundedClipBegin { bounds, .. } => *bounds,
            // 可合并的底色和边框具有相同的几何范围及裁剪。
            other => {
                let bounds = other.effect_bounds()?;
                match command.clip {
                    Some(clip) => bounds.intersection(&clip)?,
                    None => bounds,
                }
            }
        };
        Some((step.commands, bounds))
    })
}

/// 从已经绘制的命令中提取与目标区域相交的背景，顺序不变。
/// 输入应是完整的命令组。嵌套效果以最外层组为单位保留，避免破坏命令配对。
pub fn backdrop_slice(prior: &[Command], target: Rect) -> Vec<Command> {
    let mut out = Vec::new();
    for (unit, bounds) in groups(prior) {
        if bounds.intersection(&target).is_some() {
            out.extend_from_slice(unit);
        }
    }
    out
}
