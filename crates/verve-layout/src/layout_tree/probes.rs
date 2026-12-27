//! 只记录不写回几何的 ComputeSize。保留基线和折叠外边距，
//! 横向试算不能冒充双轴测量。独立排版只在行文策略相同时共享试算。
use super::{
    CacheKey, FinalCache, LayoutInput, LayoutOutput, available_space_cache_key, dependencies,
};

const PER_NODE: usize = 12;
// 包括各节点的索引。避免在大列表中给每个简单的叶子都保留多种尺寸。
const MAX_BYTES: usize = 1536 * 1024;
const MAX_ROWS: usize = MAX_BYTES / 4 / size_of::<History>();

/// FinalCache 使用紧凑的基线标志，已知尺寸会覆盖所在轴的可用空间。
/// 尺寸探测还要区分这两个值，保留原始空间避免误命中。
#[derive(Clone, Copy)]
struct Probe {
    cache: FinalCache,
    spaces: [u32; 2],
}

fn spaces(input: &LayoutInput) -> [u32; 2] {
    [
        available_space_cache_key(input.available_space.width),
        available_space_cache_key(input.available_space.height),
    ]
}

impl Probe {
    fn new(input: &LayoutInput, output: LayoutOutput) -> Self {
        let mut cache = FinalCache::blank();
        cache.store(
            CacheKey::from_input(input),
            output,
            dependencies::modes(input, false),
        );
        Self {
            cache,
            spaces: spaces(input),
        }
    }
}

#[derive(Default)]
pub(super) struct History {
    entries: Box<[Probe]>,
    len: u8,
    next: u8,
}

impl History {
    fn growth_bytes(&self) -> usize {
        let old = self.entries.len();
        ((old * 2).clamp(1, PER_NODE) - old) * size_of::<Probe>()
    }

    #[inline]
    pub(super) fn get(&self, input: &LayoutInput) -> Option<LayoutOutput> {
        let key = CacheKey::from_input(input);
        let modes = dependencies::modes(input, false);
        let space = spaces(input);
        self.entries[..self.len as usize]
            .iter()
            .rev()
            .find_map(|p| {
                if space == p.spaces {
                    p.cache.get(key, modes)
                } else {
                    None
                }
            })
    }

    fn clear(&mut self) {
        self.len = 0;
        self.next = 0;
    }

    /// 每行只在真的存在第二、第三种约束时扩容。达到预算后环形替换，
    /// 不让连续拖动中出现过的每个宽度都驻留。
    #[inline]
    pub(super) fn store(
        &mut self,
        input: &LayoutInput,
        output: LayoutOutput,
        budget: usize,
    ) -> usize {
        let len = self.len as usize;
        let probe = Probe::new(input, output);
        if len < self.entries.len() {
            self.entries[len] = probe;
            self.len += 1;
            return 0;
        }
        let cost = self.growth_bytes();
        let new_len = len + cost / size_of::<Probe>();
        if cost > 0 && cost <= budget {
            let mut entries = vec![probe; new_len].into_boxed_slice();
            entries[..len].copy_from_slice(&self.entries);
            self.entries = entries;
            self.len += 1;
            return cost;
        }
        if len != 0 {
            self.entries[self.next as usize] = probe;
            self.next = (self.next + 1) % self.len;
        }
        0
    }
}

#[derive(Default)]
pub(super) struct PageProbes {
    histories: Vec<History>,
    reserved: usize,
    // 大树预算优先给包含子树的节点，叶子单次测量不会递归展开。
    retain_leaves: bool,
}

impl PageProbes {
    pub(super) fn begin(&mut self, count: usize) {
        self.retain_leaves = count <= MAX_BYTES / (size_of::<History>() + 4 * size_of::<Probe>());
        let target = count.min(MAX_ROWS);
        let add = target.saturating_sub(self.histories.len());
        if add == 0 {
            return;
        }
        // 节点槽可以复用但不会缩短。仅为预算内的槽建索引，其余仍正常求解。
        if self.reserved + target * size_of::<History>() > MAX_BYTES {
            return;
        }
        self.histories.reserve_exact(add);
        self.histories.resize_with(target, History::default);
    }

    pub(super) fn bytes(&self) -> usize {
        self.reserved + self.histories.capacity() * size_of::<History>()
    }

    pub(super) fn release(&mut self, idx: usize) {
        if let Some(history) = self.histories.get_mut(idx) {
            self.reserved -= std::mem::size_of_val(&*history.entries);
            *history = History::default();
        }
    }

    pub(super) fn clear(&mut self, idx: usize) {
        if let Some(history) = self.histories.get_mut(idx) {
            history.clear();
        }
    }

    #[inline]
    pub(super) fn get(&self, idx: usize, input: &LayoutInput) -> Option<LayoutOutput> {
        self.histories.get(idx)?.get(input)
    }

    #[inline]
    pub(super) fn store(
        &mut self,
        idx: usize,
        input: &LayoutInput,
        output: LayoutOutput,
        container: bool,
    ) -> bool {
        if !container && !self.retain_leaves {
            return false;
        }
        let budget = MAX_BYTES.saturating_sub(self.bytes());
        let Some(history) = self.histories.get_mut(idx) else {
            return false;
        };
        if container
            && history.len as usize == history.entries.len()
            && history.entries.len() < PER_NODE
            && history.growth_bytes() > budget
        {
            return false;
        }
        self.reserved += history.store(input, output, budget);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use taffy::{AvailableSpace, RequestedAxis, RunMode, Size, SizingMode};

    fn request() -> LayoutInput {
        LayoutInput {
            run_mode: RunMode::ComputeSize,
            known_dimensions: Size {
                width: Some(20.),
                height: None,
            },
            ..LayoutInput::HIDDEN
        }
    }

    #[test]
    fn a_width_probe_cannot_replace_another_axis_or_a_different_space() {
        let mut history = History::default();
        let input = request();
        let mut output = LayoutOutput::from_outer_size(Size {
            width: 20.,
            height: 17.,
        });
        output.top_margin = taffy::CollapsibleMarginSet::from_margin(-4.);
        output.first_baselines.y = Some(12.);
        history.store(&input, output, MAX_BYTES);
        assert_eq!(history.get(&input), Some(output));
        let mut other = input;
        other.available_space.width = AvailableSpace::Definite(25.);
        assert!(history.get(&other).is_none());
        other = input;
        other.run_mode = RunMode::PerformLayout;
        assert!(history.get(&other).is_none());
        other = input;
        other.axis = RequestedAxis::Horizontal;
        assert!(history.get(&other).is_none());
        other = input;
        other.sizing_mode = SizingMode::ContentSize;
        assert!(history.get(&other).is_none());
        other = input;
        other.vertical_margins_are_collapsible.start = true;
        assert!(history.get(&other).is_none());
        assert!(size_of::<Probe>() <= 80);
    }

    #[test]
    fn percentage_height_basis_is_part_of_the_probe_key() {
        let mut history = History::default();
        let modes = [
            SizingMode::ContentSize,
            SizingMode::ContentSizeIndefiniteHeight,
            SizingMode::InherentSize,
        ];
        for (i, sizing_mode) in modes.into_iter().enumerate() {
            let input = LayoutInput {
                sizing_mode,
                ..request()
            };
            let output = LayoutOutput::from_outer_size(Size {
                width: 20.,
                height: i as f32,
            });
            history.store(&input, output, MAX_BYTES);
        }
        for (i, sizing_mode) in modes.into_iter().enumerate() {
            let input = LayoutInput {
                sizing_mode,
                ..request()
            };
            assert_eq!(history.get(&input).unwrap().size.height, i as f32);
        }
    }

    #[test]
    fn large_pages_and_recycled_nodes_obey_the_measurement_budget() {
        let mut table = PageProbes::default();
        table.begin(MAX_ROWS + 5);
        let empty = table.bytes();
        assert!(!table.store(0, &request(), LayoutOutput::DEFAULT, false));
        assert!(table.get(0, &request()).is_none());
        for i in 0..MAX_ROWS + 5 {
            table.store(i, &request(), LayoutOutput::DEFAULT, true);
        }
        assert!(table.bytes() <= MAX_BYTES);
        assert!(table.get(MAX_ROWS + 4, &request()).is_none());
        assert!(table.get(0, &request()).is_some());
        for i in 0..MAX_ROWS + 5 {
            table.release(i);
        }
        assert_eq!(table.bytes(), empty);
        assert!(table.get(0, &request()).is_none());
    }
}
