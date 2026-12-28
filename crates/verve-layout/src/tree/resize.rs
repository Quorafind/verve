//! 视口改变时，稳定的盒树直接替换少量尺寸输入。媒体查询改变了内容或
//! 结构时，重新遍历受影响的路径，静态分支继续使用原盒、布局节点和行内内容。
use std::rc::Rc;
use std::sync::Arc;

use verve_dom::css::{ContentItem, Style};
use verve_dom::dom::SlotAssignment;
use verve_dom::fxhash::{FxHashMap, FxHashSet};
use verve_dom::{NodeId, Snapshot};

use super::{BoxTree, Builder, TreeFeatures, root_font_size};
use crate::cache::resize_safe_value;
use crate::props::{BoxProps, Display};

mod metrics;

const PROPS: u8 = 1;
const DESCEND: u8 = 2;
const WALK: u8 = 4;
const FONT_ONLY: u8 = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Dimensions,
    Box,
    Subtree,
}

impl Change {
    fn include(self, key: &str) -> Self {
        match key {
            "width" | "min-width" | "max-width" | "height" | "min-height" | "max-height" => self,
            "padding" | "padding-top" | "padding-bottom" | "padding-left" | "padding-right"
            | "margin" | "margin-top" | "margin-bottom" | "margin-left" | "margin-right"
            | "gap" | "row-gap" | "column-gap" | "justify-content" | "align-items"
            | "aspect-ratio" | "border-left" | "border-right" | "border-left-color"
            | "border-right-color" | "border-left-style" | "border-right-style"
            | "border-left-width" | "border-right-width"
                if self != Self::Subtree =>
            {
                Self::Box
            }
            _ => Self::Subtree,
        }
    }
}

/// 表中下标是旧的扁平树序号。PROPS 重新读取本盒，DESCEND 让依赖父上下文的
/// 子项也重新读取，WALK 仅需向下走到脏分支。插入和删除后用 DOM 身份找原盒。
pub(crate) struct Previous {
    pub(super) tree: BoxTree,
    dirty: Vec<u8>,
    dimensions: Option<Vec<usize>>,
    stable_metrics: bool,
    unboxed: FxHashSet<NodeId>,
    pub(super) reused_props: bool,
    pub(super) preserved: Vec<usize>,
}

impl Previous {
    pub(crate) fn new(
        tree: BoxTree,
        old: &Snapshot,
        new: &Snapshot,
        restyled: &[NodeId],
    ) -> Box<Self> {
        let mut this = Self::from_tree(tree);
        if !this.classify(old, new, restyled) {
            this.dimensions = None;
            this.stable_metrics = false;
            this.dirty.fill(PROPS | DESCEND | WALK);
        }
        this
    }

    fn from_tree(mut tree: BoxTree) -> Box<Self> {
        tree.taffy.restore_styles();
        Box::new(Self {
            dirty: vec![0; tree.boxes.len()],
            tree,
            dimensions: Some(Vec::new()),
            stable_metrics: true,
            unboxed: FxHashSet::default(),
            reused_props: false,
            preserved: Vec::new(),
        })
    }

    /// 同视口变化时没有尺寸捷径。重新构造所有变动宿主的内容，跨分支输入
    /// 无法验证时仅保留求解器。回收、字体、文档和全量重算由 take_previous 排除。
    pub(crate) fn for_dom(
        tree: BoxTree,
        old: &Snapshot,
        new: &Snapshot,
        changes: &verve_dom::Changes,
    ) -> Box<Self> {
        let mut this = Self::from_tree(tree);
        this.tree.fixed_units = false;
        this.dimensions = None;
        this.stable_metrics = false;
        if old.dom.html != new.dom.html
            || old.device_pixel_ratio != new.device_pixel_ratio
            || old.url != new.url
            || !same_images(old, new)
            || root_font_size(old) != root_font_size(new)
            || this.tree.features.has(TreeFeatures::CIS_AUTO)
            || !this.tree.top_layer.is_empty()
            || !new.scroll_animations.is_empty()
            || old
                .pseudo
                .values()
                .chain(new.pseudo.values())
                .any(|p| !literal(&p.content))
            || !this.check_generated(old, new, false)
            || !this.mark_hosts(old, new, changes)
            || !this.mark_hosts(new, old, changes)
        {
            this.dirty.fill(PROPS | DESCEND | WALK);
        }
        this
    }

    /// 两个快照分别沿父链找旧宿主。新节点、文本和 display:contents 没有自己的
    /// 旧盒。失效整个宿主，覆盖匿名行的拆合、继承、包含块以及旧父级的内容。
    fn mark_hosts(
        &mut self,
        snapshot: &Snapshot,
        other: &Snapshot,
        changes: &verve_dom::Changes,
    ) -> bool {
        let dom = &snapshot.dom;
        let Some(html) = self.tree.html else {
            return false;
        };
        let mut hosts = FxHashMap::default();
        hosts.insert(dom.html, (html, false));
        let mut path = Vec::new();
        // 资源可能独立于 DOM 提交。双向核对帧的新增、消失、换代与固有尺寸。
        let canvases = snapshot.canvases.iter().filter_map(|(&id, frame)| {
            let unchanged = other.canvases.get(&id).is_some_and(|before| {
                before.generation == frame.generation
                    && before.width == frame.width
                    && before.height == frame.height
                    && Arc::ptr_eq(&before.pixels, &frame.pixels)
            });
            (!unchanged).then_some(id)
        });
        let media = snapshot
            .media
            .iter()
            .filter_map(|(&id, state)| (other.media.get(&id) != Some(state)).then_some(id));
        // same_images 已核对所有载荷。这里只剩 img 自己选中的 URL 和像素密度。
        let images = snapshot
            .image_sources
            .iter()
            .filter_map(|(&id, src)| (other.image_sources.get(&id) != Some(src)).then_some(id));
        for node in changes
            .nodes
            .iter()
            .chain(&changes.restyled)
            .copied()
            .chain(canvases)
            .chain(media)
            .chain(images)
        {
            if !dom.is_connected(node) {
                continue;
            }
            // 沿逻辑父链回溯，未分配的轻 DOM 节点也能回到宿主。文档边界
            // （如 iframe）不能按影子根处理。缓存已确认的路径，每条边只走一次。
            let mut id = node;
            let (mut index, mut in_shadow) = loop {
                if let Some(&known) = hosts.get(&id) {
                    break known;
                }
                path.push(id);
                let Some(parent) = dom.parent(id).or_else(|| dom.shadow_host(id)) else {
                    return false;
                };
                id = parent;
            };
            while let Some(id) = path.pop() {
                // 命名槽只分配宿主自己的子节点。槽重排可能改变同名槽、回退内容
                // 和继承来源，故整个宿主（无盒时为最近的有盒祖先）一起重建。
                if !in_shadow && let Some(i) = self.tree.box_of(id) {
                    index = i;
                }
                if let Some(root) = dom.shadow_root(id) {
                    if in_shadow
                        || !dom
                            .shadow(root)
                            .is_some_and(|s| s.assignment == SlotAssignment::Named)
                    {
                        return false;
                    }
                    in_shadow = true;
                }
                hosts.insert(id, (index, in_shadow));
            }
            self.dirty[index] |= PROPS | DESCEND | WALK;
        }
        true
    }

    fn classify(&mut self, old: &Snapshot, new: &Snapshot, restyled: &[NodeId]) -> bool {
        if old.dom.revision != new.dom.revision
            || old.dom.html != new.dom.html
            || old.dom.len() != new.dom.len()
            || old.device_pixel_ratio != new.device_pixel_ratio
            || old.url != new.url
            || old.image_sources != new.image_sources
            || !old.media.is_empty()
            || !new.media.is_empty()
            || !old.canvases.is_empty()
            || !new.canvases.is_empty()
            || !same_images(old, new)
            || root_font_size(old) != root_font_size(new)
            || self.tree.features.has(TreeFeatures::CIS_AUTO)
            || self.tree.features.has(TreeFeatures::CLASSIC_SCROLLBAR)
            || !self.tree.top_layer.is_empty()
            || !new.scroll_animations.is_empty()
        {
            self.tree.fixed_units = false;
            return false;
        }
        let checked = self.tree.fixed_units;
        if !checked && !fixed_units(new) {
            return false;
        }
        self.tree.fixed_units = true;
        for &id in restyled {
            let (before, after) = (old.node_style(id), new.node_style(id));
            if before.is_none() && after.is_none() {
                continue;
            }
            let (Some(before), Some(after)) = (before, after) else {
                self.tree.fixed_units = false;
                return false;
            };
            let mut changed = false;
            let mut impact = Change::Dimensions;
            let mut font_only = true;
            if !before.for_each_plain_diff(after, |key| {
                changed = true;
                impact = impact.include(key);
                font_only &= key == "font-size";
                self.stable_metrics &= metrics_only(key);
                !checked || after.get(key).is_none_or(|v| resize_safe_value(v))
            }) {
                self.tree.fixed_units = false;
                return false;
            }
            if changed {
                self.affect(new, id, impact);
                if font_only && let Some(index) = self.tree.box_of(id) {
                    self.dirty[index] |= FONT_ONLY;
                }
            }
        }
        if !self.check_generated(old, new, checked) {
            self.tree.fixed_units = false;
            return false;
        }
        true
    }

    fn check_generated(&mut self, old: &Snapshot, new: &Snapshot, checked: bool) -> bool {
        if Arc::ptr_eq(&old.pseudo, &new.pseudo) {
            return true;
        }
        for (&(id, part), next) in new.pseudo.iter() {
            if old.pseudo.get(&(id, part)).is_some_and(|prev| {
                prev.content == next.content
                    && prev.style.for_each_plain_diff(&next.style, |_| false)
            }) {
                continue;
            }
            if checked && (!plain_fixed(&next.style) || !literal(&next.content)) {
                return false;
            }
            self.stable_metrics &= old.pseudo.get(&(id, part)).is_some_and(|prev| {
                prev.content == next.content
                    && prev.style.for_each_plain_diff(&next.style, metrics_only)
                    && verve_dom::dom::pseudo_node(id, part).is_some()
            });
            self.generated(new, id, part);
        }
        for &(id, part) in old.pseudo.keys() {
            if !new.pseudo.contains_key(&(id, part)) {
                self.stable_metrics = false;
                self.generated(new, id, part);
            }
        }
        true
    }

    fn generated(&mut self, snapshot: &Snapshot, id: NodeId, part: verve_dom::css::PseudoElement) {
        if let Some(item) = verve_dom::dom::pseudo_node(id, part) {
            if let Some(i) = self.tree.box_of(item) {
                self.dirty[i] |= PROPS | DESCEND | WALK;
            }
            self.affect(snapshot, id, Change::Box);
        } else {
            self.affect(snapshot, id, Change::Subtree);
        }
    }

    fn affect(&mut self, snapshot: &Snapshot, mut id: NodeId, impact: Change) {
        if let Some(idx) = self.tree.box_of(id) {
            self.dirty[idx] &= !FONT_ONLY;
            if impact == Change::Dimensions {
                if let Some(ids) = &mut self.dimensions {
                    ids.push(idx);
                }
                self.dirty[idx] |= PROPS | WALK;
            } else {
                self.dimensions = None;
                self.dirty[idx] |= PROPS | WALK;
                if impact == Change::Subtree {
                    self.dirty[idx] |= DESCEND;
                }
            }
            return;
        }
        self.dimensions = None;
        // 无独立盒的内容需要宿主重新分行。它的兄弟没有换父级或继承源，
        // 只让原来实际穿过这条路径的后代重新读取父布局上下文。
        self.unboxed.insert(id);
        while let Some(parent) = snapshot
            .pseudo_source(id)
            .map(|p| p.0)
            .or_else(|| snapshot.dom.flat_parent(id))
        {
            if let Some(idx) = self.tree.box_of(parent) {
                self.dirty[idx] |= PROPS | WALK;
                return;
            }
            id = parent;
        }
        self.dirty.fill(PROPS | DESCEND | WALK);
    }

    fn propagate(&mut self, snapshot: &Snapshot) {
        let t = &self.tree;
        for (i, node) in t.boxes.iter().enumerate() {
            let Some(p) = node.flat_parent() else {
                continue;
            };
            let ancestors = self.dirty[p];
            if ancestors & DESCEND != 0 {
                self.dirty[i] |= PROPS | DESCEND | WALK;
            } else if ancestors & WALK != 0 && !self.unboxed.is_empty() {
                // 匿名行与宿主使用相同的 DOM 编号，不能在这里截断路径。
                // 下一层独立盒才能判断是否经过刚改为 Flex/Grid 的包装元素。
                if node.anonymous {
                    self.dirty[i] |= WALK;
                } else if through_changed_parent(
                    snapshot,
                    node.node,
                    t.boxes[p].node,
                    &self.unboxed,
                ) {
                    self.dirty[i] |= PROPS | DESCEND | WALK;
                }
            }
        }
    }

    pub(super) fn prepare_branches(&mut self, snapshot: &Snapshot, rebuild: bool) {
        self.propagate(snapshot);
        let t = &mut self.tree;
        for i in 0..t.boxes.len() {
            if self.dirty[i] & PROPS != 0 {
                continue;
            }
            let node = &t.boxes[i];
            if Some(i) == t.html
                || Some(i) == t.body
                || node.props.rendered_legend
                || node.props.display == Display::Table
                // SVG 定义可在任意分支新增、修改或消失，消费者要重新解析引用。
                || (rebuild && snapshot.node_style(node.node).is_some_and(super::references_svg))
                || t.markers.contains_key(&i)
                || node.parent() != node.flat_parent()
            {
                self.dirty[i] |= PROPS | WALK;
            }
            if self.dirty[i] & PROPS == 0 && node.props.style.is_none() {
                let initial = t.taffy.style_rc(node.taffy).expect("retained style");
                Rc::make_mut(&mut t.boxes[i].props).style = Some(Rc::clone(initial));
            }
        }
        for i in (0..t.boxes.len()).rev() {
            if self.dirty[i] != 0
                && let Some(p) = t.boxes[i].flat_parent()
            {
                // 表单与替换元素可能读取后代内容作为自身的固有尺寸。
                self.dirty[p] |= if rebuild { PROPS | WALK } else { WALK };
            }
        }
        if crate::trace::enabled() {
            crate::trace::instant(
                "layout",
                "dirty_boxes",
                &[
                    (
                        "props",
                        self.dirty.iter().filter(|&&v| v & PROPS != 0).count() as u64,
                    ),
                    (
                        "descend",
                        self.dirty.iter().filter(|&&v| v & DESCEND != 0).count() as u64,
                    ),
                    (
                        "walk",
                        self.dirty.iter().filter(|&&v| v & WALK != 0).count() as u64,
                    ),
                ],
            );
        }
    }

    pub(super) fn props(&mut self, id: NodeId) -> Option<Rc<BoxProps>> {
        let idx = self.tree.box_of(id)?;
        if self.dirty[idx] & PROPS != 0 {
            return None;
        }
        self.reused_props = true;
        Some(self.tree.boxes[idx].props.clone())
    }
}

fn metrics_only(name: &str) -> bool {
    name == "font-size" || Change::Dimensions.include(name) == Change::Dimensions
}

fn through_changed_parent(
    snapshot: &Snapshot,
    mut id: NodeId,
    host: NodeId,
    changed: &FxHashSet<NodeId>,
) -> bool {
    while id != host {
        let Some(parent) = snapshot
            .pseudo_source(id)
            .map(|p| p.0)
            .or_else(|| snapshot.dom.flat_parent(id))
        else {
            return true;
        };
        if changed.contains(&parent) {
            return true;
        }
        id = parent;
    }
    false
}

fn same_images(old: &Snapshot, new: &Snapshot) -> bool {
    old.images.len() == new.images.len()
        && old.images.iter().all(|(key, a)| {
            new.images.get(key).is_some_and(|b| {
                a.natural == b.natural && a.mime == b.mime && Arc::ptr_eq(&a.bytes, &b.bytes)
            })
        })
}

impl BoxTree {
    pub(crate) fn recheck_units_on_resize(&mut self) {
        self.fixed_units = false;
    }

    /// 仅绘制或移动的更新也会推进快照。保留原求解状态时，须同步维护
    /// 已验证的视口单位条件，尤其是通过 CSS 变量间接设置的位置。
    pub(crate) fn note_look_change(
        &mut self,
        old: &Snapshot,
        new: &Snapshot,
        changes: &verve_dom::Changes,
    ) {
        if changes.is_empty() {
            return;
        }
        if changes.restyled_all
            || !changes.removed.is_empty()
            || changes
                .nodes
                .iter()
                .any(|&id| !crate::incremental::same_but_style(old, new, id))
        {
            self.taffy.forget_settle();
            self.fixed_units = false;
            return;
        }
        self.fixed_units &= Arc::ptr_eq(&old.pseudo, &new.pseudo);
        if self.fixed_units {
            self.fixed_units = changes.restyled.iter().all(|&id| {
                let Some(after) = new.node_style(id) else {
                    return false;
                };
                old.node_style(id).is_some_and(|before| {
                    before.for_each_plain_diff(after, |key| {
                        after.get(key).is_none_or(|v| resize_safe_value(v))
                    })
                })
            });
        }
    }
}

fn plain_fixed(style: &Style) -> bool {
    style
        .plain_iter()
        .all(|(_, value)| resize_safe_value(value))
}

fn literal(content: &[ContentItem]) -> bool {
    content
        .iter()
        .all(|piece| matches!(piece, ContentItem::Text(_) | ContentItem::Image(_)))
}

/// 未在级联阶段化为 px 的相对单位仍由布局层求值。首次复用检查所有普通
/// 属性和 SVG 尺寸，之后只有样式差异和伪元素差异可能引入新依赖。
fn fixed_units(snapshot: &Snapshot) -> bool {
    if !snapshot
        .pseudo
        .values()
        .all(|p| literal(&p.content) && plain_fixed(&p.style))
    {
        return false;
    }
    let mut pending = vec![snapshot.dom.html];
    while let Some(id) = pending.pop() {
        if snapshot.node_style(id).is_some_and(|s| !plain_fixed(s)) {
            return false;
        }
        if let Some(node) = snapshot.dom.get(id)
            && node.tag() == Some("svg")
            && ["width", "height"]
                .iter()
                .any(|name| node.attr(name).is_some_and(|v| !resize_safe_value(v)))
        {
            return false;
        }
        pending.extend(snapshot.dom.flat_children(id));
    }
    true
}

impl Builder<'_> {
    /// 完整保留已验证的分支。盒子下标仅平移，布局节点 ID 不变。
    /// 原子盒与匿名行只能跟随干净的宿主一起移动，重挂的绝对定位需重新挂接。
    pub(super) fn take_branch(
        &mut self,
        node: NodeId,
        parent: Option<usize>,
        out: &mut Vec<usize>,
    ) -> bool {
        let Some(retained) = &mut self.previous else {
            return false;
        };
        let t = &retained.tree;
        let Some(start) = t.box_of(node) else {
            return false;
        };
        if retained.dirty[start] != 0
            || self.cell.is_some()
            || t.boxes[start].atomic
            || t.boxes[start].anonymous
        {
            return false;
        }
        let first = self.boxes.len();
        let shifted = |prior: usize| first + (prior - start);
        for idx in start..t.boxes.len() {
            let old = &t.boxes[idx];
            if idx != start && old.flat_parent().is_none_or(|p| p < start) {
                break;
            }
            debug_assert_eq!(retained.dirty[idx], 0);
            let mut item = old.clone();
            let new_parent = if idx == start {
                parent
            } else {
                old.flat_parent().map(shifted)
            };
            item.set_flat_parent(new_parent);
            item.set_parent(new_parent);
            if idx != start {
                self.unsupported += item.props.unsupported;
            }
            self.box_children.push(
                t.children(idx)
                    .iter()
                    .map(|&i| shifted(i as usize))
                    .collect(),
            );
            retained.preserved.push(self.boxes.len());
            self.boxes.push(item);
        }
        out.push(first);
        true
    }
}
