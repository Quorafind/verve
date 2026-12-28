//! 按绘制顺序借用原清单。窗口后端自行选择直接绘制或将整步交给软件绘制。

use super::{Command, Paint, Shape};
use crate::{masked, screenshot};

#[derive(Clone, Copy, Debug)]
pub struct PaintStep<'a> {
    /// 此步之前的全部命令，供混合和背景滤镜采样。
    pub prior: &'a [Command],
    /// 非空。单条命令、含首尾的效果组，或可合并的填充和边框。
    pub commands: &'a [Command],
    // 记录匹配结果，截断时最后一条可能是同种内层组的结束命令。
    end: usize,
}

impl<'a> PaintStep<'a> {
    /// 效果组内部的命令。截断的组保留所有剩余内容。
    pub fn inner(&self) -> &'a [Command] {
        self.commands.get(1..self.end).unwrap_or_default()
    }
}

/// 顺序遍历顶层绘制步骤；嵌套组由宿主按需处理，不分配中间清单。
pub fn paint_steps(commands: &[Command]) -> impl Iterator<Item = PaintStep<'_>> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let (prior, rest) = commands.split_at(at);
        let end = match &rest.first()?.shape {
            Shape::MaskBegin(_) => masked::group_len(rest),
            Shape::FilterBegin { .. } => screenshot::filter_group_len(rest),
            Shape::TransformBegin(_) => masked::transform_group_len(rest),
            Shape::BlendBegin(_) => masked::blend_group_len(rest),
            Shape::TextClipBegin(_) => masked::text_clip_group_len(rest),
            Shape::RoundedClipBegin { .. } => masked::rounded_clip_group_len(rest),
            Shape::OpacityBegin(_) => masked::opacity_group_len(rest),
            Shape::Fill { .. } if rest.len() > 1 && filled_border(&rest[0], &rest[1]) => 1,
            _ => 0,
        };
        let unit = &rest[..(end + 1).min(rest.len())];
        at += unit.len();
        Some(PaintStep {
            prior,
            commands: unit,
            end,
        })
    })
}

/// 一次绘制底色和边框，避免圆角抗锯齿在两次混合时留下光晕。
fn filled_border(fill: &Command, border: &Command) -> bool {
    let (
        Shape::Fill {
            bounds,
            radii,
            paint,
        },
        Shape::Border {
            bounds: outer,
            radii: corners,
            color,
            ..
        },
    ) = (&fill.shape, &border.shape)
    else {
        return false;
    };
    fill.clip == border.clip
        && bounds == outer
        && radii == corners
        && color[3] > 0.
        && match paint {
            Paint::Solid(c) => c[3] >= 0.999,
            Paint::Linear { from, to, .. } => from.0[3] >= 0.999 && to.0[3] >= 0.999,
            Paint::Raster { .. } => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::flatten_gpu_group;
    use verve_dom::Rect;

    fn cmd(shape: Shape) -> Command {
        Command { clip: None, shape }
    }

    fn fill(paint: Paint) -> Command {
        cmd(Shape::Fill {
            bounds: Rect::new(0., 0., 20., 16.),
            radii: [4.; 4],
            paint,
        })
    }

    fn border() -> Command {
        cmd(Shape::Border {
            bounds: Rect::new(0., 0., 20., 16.),
            radii: [4.; 4],
            widths: [1.; 4],
            color: [1.; 4],
            dashed: false,
        })
    }

    #[test]
    fn steps_borrow_ordered_prefix_and_keep_nested_groups_whole() {
        let commands = [
            fill(Paint::Solid([1.; 4])),
            border(),
            cmd(Shape::OpacityBegin(0.5)),
            cmd(Shape::OpacityBegin(0.3)),
            border(),
            cmd(Shape::OpacityEnd),
            cmd(Shape::OpacityEnd),
            cmd(Shape::BackdropFilter {
                bounds: Rect::new(1., 2., 3., 4.),
                radii: [0.; 4],
                filters: vec![],
            }),
        ];
        let mut steps = paint_steps(&commands);
        let pair = steps.next().unwrap();
        assert!(pair.prior.is_empty());
        assert_eq!(pair.commands, &commands[..2]);
        let group = steps.next().unwrap();
        assert_eq!(group.prior, pair.commands);
        assert_eq!(group.commands, &commands[2..7]);
        assert_eq!(group.inner(), &commands[3..6]);
        let backdrop = steps.next().unwrap();
        assert!(std::ptr::eq(backdrop.prior, &commands[..7]));
        assert_eq!(backdrop.commands, &commands[7..]);
        assert!(steps.next().is_none());
        let truncated = paint_steps(&commands[2..6]).next().unwrap();
        assert_eq!(truncated.commands, &commands[2..6]);
        assert_eq!(truncated.inner(), &commands[3..6]);
    }

    #[test]
    fn filled_border_requires_matching_clip_geometry_and_opaque_stops() {
        let gradient = |alpha| {
            fill(Paint::Linear {
                angle: 90.,
                from: ([1.; 4], 0.),
                to: ([1., 1., 1., alpha], 1.),
            })
        };
        assert_eq!(paint_steps(&[gradient(1.), border()]).count(), 1);
        assert_eq!(paint_steps(&[gradient(0.9), border()]).count(), 2);
        assert_eq!(
            paint_steps(&[fill(Paint::Solid([0.5; 4])), border()]).count(),
            2
        );
        let mut other = border();
        other.clip = Some(Rect::new(1., 0., 20., 16.));
        assert_eq!(paint_steps(&[gradient(1.), other.clone()]).count(), 2);
        other.clip = None;
        if let Shape::Border { radii, .. } = &mut other.shape {
            radii[0] = 1.;
        }
        assert_eq!(paint_steps(&[gradient(1.), other]).count(), 2);
    }

    #[test]
    fn gpu_fold_preserves_video_order_and_rejects_overlapping_opacity() {
        let video = |x, alpha| {
            let bounds = Rect::new(x, 0., 20., 10.);
            cmd(Shape::Video {
                bounds,
                visible: bounds,
                radii: [0.; 4],
                node: 5,
                alpha,
            })
        };
        let mut commands = [
            cmd(Shape::OpacityBegin(0.5)),
            cmd(Shape::TransformBegin([1., 0., 0., 1., 20., 0.])),
            video(1., 0.8),
            cmd(Shape::TransformEnd),
            video(0., 1.),
            cmd(Shape::OpacityEnd),
        ];
        assert_eq!(
            flatten_gpu_group(&commands).unwrap(),
            [video(21., 0.4), video(0., 0.5)]
        );
        commands[4] = video(10., 1.);
        assert!(flatten_gpu_group(&commands).is_none());
    }
}
