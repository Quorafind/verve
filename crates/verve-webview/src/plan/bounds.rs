//! 供窗口绘制和离线截图共用的命令组边界。查询背景时保留整组效果及原始顺序。
use verve_dom::Rect;
use verve_layout::Affine2D;

use super::{Command, Shape};
use crate::masked::{
    blend_group_len, group_len, opacity_group_len, rounded_clip_group_len, text_clip_group_len,
    transform_group_len,
};
use crate::screenshot::{filter_group_len, filter_margin};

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
fn groups(mut rest: &[Command]) -> impl Iterator<Item = (&[Command], Rect)> {
    std::iter::from_fn(move || {
        while !rest.is_empty() {
            let (step, bounds) = top_unit_bounds(rest);
            let (unit, next) = rest.split_at(step.clamp(1, rest.len()));
            rest = next;
            if let Some(bounds) = bounds {
                return Some((unit, bounds));
            }
        }
        None
    })
}

/// Returns `(command_count, bounds)` for the single top-level command or effect group at `slice[0]`.
fn top_unit_bounds(slice: &[Command]) -> (usize, Option<Rect>) {
    match &slice[0].shape {
        Shape::MaskBegin(mask) => {
            let len = group_len(slice);
            (len + 1, Some(mask.bounds))
        }
        Shape::FilterBegin { bounds, filters } => {
            let len = filter_group_len(slice);
            let m = filter_margin(filters);
            let expanded = Rect::new(
                bounds.x - m,
                bounds.y - m,
                bounds.width + 2. * m,
                bounds.height + 2. * m,
            );
            (len + 1, Some(expanded))
        }
        Shape::TransformBegin(matrix) => {
            let len = transform_group_len(slice);
            let inner = commands_bounds(&slice[1..len.min(slice.len())]);
            (len + 1, inner.map(|b| transform_rect(b, *matrix)))
        }
        Shape::BlendBegin(_) => {
            let len = blend_group_len(slice);
            let inner = commands_bounds(&slice[1..len.min(slice.len())]);
            (len + 1, inner)
        }
        Shape::TextClipBegin(plan) => {
            let len = text_clip_group_len(slice);
            (len + 1, Some(plan.bounds))
        }
        Shape::RoundedClipBegin { bounds, .. } => {
            let len = rounded_clip_group_len(slice);
            (len + 1, Some(*bounds))
        }
        Shape::OpacityBegin(_) => {
            let len = opacity_group_len(slice);
            let inner = commands_bounds(&slice[1..len.min(slice.len())]);
            (len + 1, inner)
        }
        other => {
            let mut b = other.effect_bounds();
            if let (Some(r), Some(clip)) = (b, slice[0].clip) {
                b = r.intersection(&clip);
            }
            (1, b)
        }
    }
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
