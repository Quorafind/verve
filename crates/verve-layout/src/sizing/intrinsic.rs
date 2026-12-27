//! 首遍排版前即可确定的内在宽。子网格依赖、原子行内盒等仍等实际包含块产生后再算。
use super::{BoxTree, Display, IndependentSize, IntrinsicSize, TextMeasurer, length, with_styles};
use crate::tree::TreeFeatures;
use taffy::{AvailableSpace, CompactLength, Style};

/// 所有内在宽都只缓存内容区，不能把带父级内边距的边框宽带到下一轮。
pub(super) fn content_width(
    tree: &mut BoxTree,
    index: usize,
    space: AvailableSpace,
    resolved: Option<&Style>,
    independent: bool,
    measurer: &dyn TextMeasurer,
) -> f32 {
    let node = tree.boxes[index].taffy;
    let key = usize::from(space == AvailableSpace::MaxContent);
    let mut values = [None; 2];
    if independent
        && let Some(IndependentSize::Content(previous)) = tree.taffy.independent_size(node)
    {
        if let Some(width) = previous[key] {
            return width;
        }
        values = previous;
    }
    if let Some(style) = resolved {
        with_styles(tree, vec![(node, style.clone())], |tree| {
            tree.layout_alone(index, space, measurer);
        });
    } else {
        tree.layout_alone(index, space, measurer);
    }
    let width = tree.taffy.layout(node).map_or(0., |l| {
        let around = l.border.left + l.border.right + l.padding.left + l.padding.right;
        (l.size.width - around).max(0.)
    });
    if independent {
        values[key] = Some(width);
        tree.taffy
            .remember_size(node, IndependentSize::Content(values));
    }
    width
}

/// 没有显式轨道时，subgrid_slice_range 返回空范围，不需要等父网格反馈。
fn needs_tracks(tree: &BoxTree, index: usize) -> bool {
    let node = &tree.boxes[index];
    let [cols, rows] = node.props.subgrid;
    if !cols && !rows {
        return false;
    }
    let Some(parent) = node
        .parent()
        .and_then(|p| tree.taffy.style(tree.boxes[p].taffy).ok())
    else {
        return true;
    };
    parent.writing_mode.is_vertical()
        || parent.grid_template_areas.is_some()
        || (cols && !parent.grid_template_columns.is_empty())
        || (rows && !parent.grid_template_rows.is_empty())
}

fn needs_page(tree: &BoxTree, root: usize, pending: &mut Vec<u32>) -> bool {
    pending.clear();
    pending.extend_from_slice(tree.children(root));
    while let Some(child) = pending.pop() {
        let index = child as usize;
        let item = &tree.boxes[index];
        let p = &item.props;
        if item.atomic
            || p.intrinsic_width.is_some()
            || p.intrinsic_height.is_some()
            || p.intrinsic_limits().is_some()
            || p.calc_size().is_some()
            || p.multicol().is_some()
            || p.padding_percent != [None; 2]
            || needs_tracks(tree, index)
            || tree
                .taffy
                .get_node_context(item.taffy)
                .is_some_and(|ifc| !ifc.atoms.is_empty())
        {
            return true;
        }
        pending.extend_from_slice(tree.children(index));
    }
    false
}

fn direct_grid(tree: &BoxTree, index: usize) -> Option<(AvailableSpace, f32)> {
    let node = &tree.boxes[index];
    let props = &node.props;
    let space = match props.intrinsic_width? {
        IntrinsicSize::Min => AvailableSpace::MinContent,
        IntrinsicSize::Max => AvailableSpace::MaxContent,
        _ => return None,
    };
    if props.display != Display::Grid
        || node.atomic
        || props.position.is_out_of_flow()
        || props.is_vertical_writing_mode()
        || props.intrinsic_height.is_some()
        || props.intrinsic_limits().is_some()
        || props.calc_size().is_some()
        || props.subgrid != [false; 2]
        || props.multicol().is_some()
        || props.padding_percent != [None; 2]
    {
        return None;
    }
    let style = tree.taffy.style(node.taffy).ok()?;
    if style.display != taffy::Display::Grid
        || !style.size.width.is_auto()
        || !style.min_size.width.is_auto()
        || !style.max_size.width.is_auto()
        || crate::atoms::has_percentages(style)
    {
        return None;
    }
    let px = |v: taffy::LengthPercentage| {
        let raw = v.into_raw();
        (raw.tag() == CompactLength::LENGTH_TAG).then(|| raw.value())
    };
    let around = px(style.border.left)?
        + px(style.border.right)?
        + px(style.padding.left)?
        + px(style.padding.right)?;
    Some((space, around))
}

/// 直接写入已解出的约束。没有解出的目标保持原有子项优先顺序。
pub(crate) fn resolve_grids(
    tree: &mut BoxTree,
    targets: &mut Vec<usize>,
    measurer: &dyn TextMeasurer,
) {
    let _span = crate::trace::span("layout", "independent_grid");
    if tree.floats || tree.features.has(TreeFeatures::CLASSIC_SCROLLBAR) {
        return;
    }
    let mut pending = Vec::new();
    let count = targets.len();
    targets.retain(|&index| {
        let Some((space, around)) = direct_grid(tree, index) else {
            return true;
        };
        if needs_page(tree, index, &mut pending) {
            return true;
        }
        let node = tree.boxes[index].taffy;
        let Ok(mut style) = tree.taffy.style(node).cloned() else {
            return true;
        };
        let key = usize::from(space == AvailableSpace::MaxContent);
        let mut values = match tree.taffy.independent_size(node) {
            Some(IndependentSize::Content(values)) => values,
            _ => [None; 2],
        };
        let width = if let Some(width) = values[key] {
            width
        } else {
            let available = taffy::Size {
                width: space,
                height: AvailableSpace::MaxContent,
            };
            let Some(size) = tree.solve_branch(index, available, measurer, true) else {
                return true;
            };
            let width = (size.width - around).max(0.);
            values[key] = Some(width);
            tree.taffy
                .remember_size(node, IndependentSize::Content(values));
            width
        };
        let outer = width + around;
        style.size.width = length(if style.box_sizing == taffy::BoxSizing::BorderBox {
            outer
        } else {
            (outer - around).max(0.)
        });
        tree.taffy.set_style(node, style).is_err()
    });
    if targets.len() != count {
        tree.invalidate_room_fits();
        crate::trace::instant(
            "layout",
            "intrinsic_grids",
            &[("count", (count - targets.len()) as u64)],
        );
    }
}
