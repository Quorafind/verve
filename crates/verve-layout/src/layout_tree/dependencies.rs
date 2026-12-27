//! 把不参与本次求解的外部尺寸从缓存键中剔除。求解器始终接收原参数。
//! 子项的百分比以当前盒的内容区为基准，只有这个盒自己读取父尺寸时，
//! 父尺寸才是缓存键的一部分。独立测量、固有比例、浮动等路径保留原约束。
use super::{AvailableSpace, CompactLength, Display, LayoutInput, Style};
use taffy::{RequestedAxis, RunMode, SizingMode};

const PARENT_W: u8 = 1;
const PARENT_H: u8 = 2;
const WIDTH: u8 = 4;
const HEIGHT: u8 = 8;
const VERTICAL: u8 = 16;
const BLOCK: u8 = 32;
const GRID: u8 = 64;
const EDGES: u8 = 128;

#[derive(Clone, Copy, Default)]
pub(super) struct Dependencies(u8);

impl Dependencies {
    pub(super) fn read(style: &Style) -> Self {
        let relative =
            |raw: CompactLength| raw.tag() == CompactLength::PERCENT_TAG || raw.is_calc();
        let sides = [style.padding, style.border].iter().any(|rect| {
            [rect.top, rect.bottom, rect.left, rect.right]
                .iter()
                .any(|edge| relative(edge.into_raw()))
        }) || [
            style.margin.left,
            style.margin.right,
            style.margin.top,
            style.margin.bottom,
        ]
        .iter()
        .any(|edge| relative(edge.into_raw()));
        let mut bits = if sides { PARENT_W | EDGES } else { 0 };
        for size in [style.size, style.min_size, style.max_size] {
            if relative(size.width.into_raw()) {
                bits |= PARENT_W;
            }
            if relative(size.height.into_raw()) {
                bits |= PARENT_H;
            }
        }
        if style.size.width.into_raw().tag() == CompactLength::LENGTH_TAG {
            bits |= WIDTH;
        }
        if style.size.height.into_raw().tag() == CompactLength::LENGTH_TAG {
            bits |= HEIGHT;
        }
        if style.writing_mode.is_vertical() {
            bits |= VERTICAL;
        }
        if matches!(style.display, Display::Block | Display::FlowRoot) {
            bits |= BLOCK;
        }
        if style.display == Display::Grid {
            bits |= GRID;
        }
        Self(bits)
    }

    #[inline]
    pub(super) fn has_edges(self) -> bool {
        self.0 & EDGES != 0
    }

    #[inline]
    pub(super) fn key(
        self,
        mut input: LayoutInput,
        style: &Style,
        container: bool,
        has_text: bool,
    ) -> LayoutInput {
        if self.0 & VERTICAL != 0 {
            return input;
        }
        let inherent = input.sizing_mode == taffy::SizingMode::InherentSize;
        let leaf = !container && (self.0 & GRID == 0 || has_text);
        // 叶子的内容探测忽略指定尺寸，但百分比边距始终需要基准。
        // 垂直 Grid 中的叶子以父高为基准，普通水平容器以父宽为基准。
        let intrinsic = leaf && !inherent && !self.has_edges();
        if intrinsic || self.0 & PARENT_W == 0 {
            input.parent_size.width = None;
        }
        if intrinsic || (self.0 & PARENT_H == 0 && (container || !self.has_edges())) {
            input.parent_size.height = None;
        }
        // 已知尺寸优先于外部可用空间。Grid 还根据外部空间是否确定
        // 决定要不要重算轨道，保留这个判定，但不必按具体像素重复求解。
        let covered = |space: AvailableSpace| {
            if self.0 & GRID != 0 && space.is_definite() {
                AvailableSpace::Definite(0.)
            } else {
                AvailableSpace::MaxContent
            }
        };
        // 空叶的测量恒为零。水平行文只读取可用宽，实际指定的高仍在键中。
        if (leaf && !has_text)
            || input.known_dimensions.width.is_some()
            || (inherent && self.0 & WIDTH != 0)
        {
            input.available_space.width = covered(input.available_space.width);
        }
        if leaf
            || input.known_dimensions.height.is_some()
            || (inherent && self.0 & HEIGHT != 0)
            || (container && self.0 & BLOCK != 0)
        {
            input.available_space.height = covered(input.available_space.height);
        }
        if input.run_mode == RunMode::ComputeSize {
            self.probe(&mut input, style, leaf);
        }
        input
    }

    /// 只合并相应算法根本不会区分的探测。仍把未修改的输入传给求解器。
    #[inline]
    fn probe(self, input: &mut LayoutInput, style: &Style, leaf: bool) {
        let inherent = input.sizing_mode == SizingMode::InherentSize;
        if input.axis == RequestedAxis::Vertical {
            input.axis = RequestedAxis::Both;
        }
        if !leaf && self.0 & BLOCK != 0 {
            // 不定高的内容探测会改变块级子项的百分比高度与外边距折叠。
            return;
        }
        input.vertical_margins_are_collapsible = taffy::Line::FALSE;
        if !inherent {
            input.sizing_mode = SizingMode::ContentSize;
        }
        if leaf {
            input.axis = RequestedAxis::Both;
            return;
        }
        if self.0 & GRID != 0 && input.available_space.height == AvailableSpace::MinContent {
            // 水平 Grid 把块轴上的 min-content 当作 max-content。
            input.available_space.height = AvailableSpace::MaxContent;
        }
        let known = input.known_dimensions;
        let auto = |v: taffy::Dimension| {
            matches!(
                v.into_raw().tag(),
                CompactLength::AUTO_TAG | CompactLength::CONTENT_TAG
            )
        };
        let no_ratio = style.aspect_ratio.is_none();
        if inherent
            && (auto(style.size.width) && auto(style.size.height)
                || no_ratio
                    && (known.width.is_some() || auto(style.size.width))
                    && (known.height.is_some() || auto(style.size.height)))
        {
            // Flex 与 Grid 的两种测量都应用 min/max，仅首选尺寸的读取不同。
            input.sizing_mode = SizingMode::ContentSize;
        }
        // 已知宽但高未定时，Horizontal 可以提前返回零高，不能当作双轴结果。
        // Flex 的上下限相遇也会确定宽，只有排除这种情况才能合并。
        let height_known = known.height.is_some() || (inherent && self.0 & HEIGHT != 0);
        let width_unknown = known.width.is_none()
            && no_ratio
            && (!inherent || auto(style.size.width))
            && (self.0 & GRID != 0 || auto(style.min_size.width) || auto(style.max_size.width));
        if height_known || width_unknown {
            input.axis = RequestedAxis::Both;
        }
    }
}

/// 最终布局键的附加条件放入已有对齐空隙，避免扩大每个布局节点。
#[inline]
pub(super) fn modes(input: &LayoutInput, page: bool) -> u16 {
    let margins = input.vertical_margins_are_collapsible;
    (input.sizing_mode as u16)
        | (u16::from(margins.start) << 2)
        | (u16::from(margins.end) << 3)
        | (u16::from(input.known_dimensions.width.is_some()) << 4)
        | (u16::from(input.known_dimensions.height.is_some()) << 5)
        | (u16::from(input.available_space.width.is_definite()) << 6)
        | (u16::from(input.available_space.height.is_definite()) << 7)
        | ((input.axis as u16) << 8)
        | (u16::from(page) << 10)
        | (u16::from(input.parent_size.width.is_some()) << 11)
        | (u16::from(input.parent_size.height.is_some()) << 12)
        | (u16::from(input.run_mode == taffy::RunMode::PerformLayout) << 13)
}
