//! 尺寸与字号单独变化时，先检查所有待更新的盒子，再一次写回。
//! 任何一项需要改变树结构都会退回按分支构造，不能留下部分更新。
use std::rc::Rc;
use std::sync::Arc;

use verve_dom::Snapshot;
use verve_dom::dom::Namespace;

use super::{BoxTree, Builder, FONT_ONLY, PROPS, Previous};
use crate::cache::{LayoutCache, is_cacheable_box};
use crate::inline::{Ifc, Parts};
use crate::measure::TextMeasurer;
use crate::props::{BoxProps, Display, ParentFlow};
use crate::tree::{BoxNode, FontRegistry, read_props, root_font_size};

struct Patch {
    index: usize,
    props: Rc<BoxProps>,
    parts: Option<Parts>,
}

impl Previous {
    pub(in crate::tree) fn patch_metrics(
        &mut self,
        snapshot: &Snapshot,
        measurer: &Arc<dyn TextMeasurer>,
        fonts: &FontRegistry,
        cache: &mut LayoutCache,
    ) -> bool {
        if !self.stable_metrics {
            return false;
        }
        let extended = self.dimensions.is_none();
        let local;
        let indices = match &self.dimensions {
            Some(items) => items,
            None => {
                self.propagate(snapshot);
                local = self
                    .dirty
                    .iter()
                    .enumerate()
                    .filter_map(|(i, flags)| (flags & PROPS != 0).then_some(i))
                    .collect::<Vec<_>>();
                &local
            }
        };
        let mut patches = Vec::with_capacity(indices.len());
        let root = root_font_size(snapshot);
        let mut builder = Builder::scratch(snapshot, measurer, fonts, cache);
        for &index in indices {
            let tree = &self.tree;
            let node = &tree.boxes[index];
            if !can_patch(tree, index, extended) {
                return false;
            }
            let only_font = self.dirty[index] & FONT_ONLY != 0;
            let props = if only_font && font_independent(snapshot, node) {
                Rc::clone(&node.props)
            } else if let Some(next) = read_metrics(snapshot, tree, index, &**measurer, root) {
                Rc::new(next)
            } else {
                return false;
            };
            let parts = if let Some(ifc) = tree.taffy.get_node_context(node.taffy) {
                if !ifc.atoms.is_empty() || node.has_children() {
                    return false;
                }
                let Some(parts) = builder.reread_inline(node.node, &props, &[]) else {
                    return false;
                };
                Some(parts)
            } else {
                None
            };
            if parts.is_some() || !Rc::ptr_eq(&props, &node.props) {
                patches.push(Patch {
                    index,
                    props,
                    parts,
                });
            }
        }
        let name = if extended {
            "patch_metrics"
        } else {
            "patch_dimensions"
        };
        crate::trace::instant("layout", name, &[("nodes", patches.len() as u64)]);
        for patch in patches {
            patch.install(&mut self.tree);
        }
        self.tree.restart_viewport(snapshot.viewport);
        true
    }
}

fn can_patch(tree: &BoxTree, index: usize, extended: bool) -> bool {
    let node = &tree.boxes[index];
    if node.atomic
        || node.anonymous
        || node.ghost().is_some()
        || Some(index) == tree.html
        || node.parent() != node.flat_parent()
        || matches!(node.props.display, Display::Table | Display::ListItem)
        || node.props.rendered_legend
    {
        return false;
    }
    tree.children(index).iter().all(|&child| {
        let child = &tree.boxes[child as usize];
        // 纯宽高变化不改变匿名行的内容。可用行宽仍由本次排版决定。
        !child.anonymous
            || !extended
                && !child.has_children()
                && child.props.display != Display::Table
                && tree
                    .taffy
                    .get_node_context(child.taffy)
                    .is_some_and(|ifc| ifc.atoms.is_empty())
    })
}

/// 字号变动仍须重读文字和行内片段。仅在普通 HTML 盒不使用字体单位时，
/// 省去重新解析它的布局与绘制属性。控件、图像、多栏默认间距等均例外。
fn font_independent(snapshot: &Snapshot, node: &BoxNode) -> bool {
    if node.props.draws_itself || node.props.multicol().is_some() || node.props.top_layer {
        return false;
    }
    let Some(dom) = snapshot.dom.get(node.node) else {
        return false;
    };
    let Some(style) = snapshot.node_style(node.node) else {
        return false;
    };
    dom.namespace == Namespace::Html
        && is_cacheable_box(dom.tag(), style, None)
        && style.plain_iter().all(|(_, value)| !uses_font(value))
}

/// 覆盖嵌套表达式中的 em、ex、ch、cap、ic、lh 及相应的根单位。
fn uses_font(value: &str) -> bool {
    let mut numeric = false;
    for &c in value.as_bytes() {
        if c == b'\\'
            || numeric && matches!(c.to_ascii_lowercase(), b'e' | b'c' | b'i' | b'l' | b'r')
        {
            return true;
        }
        numeric = c.is_ascii_digit() || c == b'.';
    }
    false
}

fn read_metrics(
    snapshot: &Snapshot,
    tree: &BoxTree,
    index: usize,
    measurer: &dyn TextMeasurer,
    root: f32,
) -> Option<BoxProps> {
    let node = &tree.boxes[index];
    let parent = node.flat_parent().map(|i| &tree.boxes[i].props);
    let mut context = parent.map_or(ParentFlow::Other, |p| {
        ParentFlow::from_box(p.display, p.is_vertical_writing_mode())
    });
    if node.props.position.is_out_of_flow() {
        if parent.is_some_and(|p| p.flex_cross_flip()) {
            return None;
        }
        if !context.is_grid() {
            context = ParentFlow::Other;
        }
    }
    let mut props = read_props(
        snapshot,
        measurer,
        root,
        node.node,
        (
            parent.and_then(|p| p.grid_areas()),
            parent.is_some_and(|p| p.display.is_flex_or_grid()),
            context,
        ),
        None,
    );
    if Some(index) == tree.body && node.props.overflow != props.overflow {
        props.overflow = node.props.overflow;
        props.style_mut().overflow = node
            .props
            .style
            .as_deref()
            .unwrap_or_else(|| tree.taffy.style(node.taffy).expect("body style"))
            .overflow;
    }
    node.props.same_structure(&props).then_some(props)
}

impl Patch {
    fn install(self, tree: &mut BoxTree) {
        let Self {
            index,
            props,
            parts,
        } = self;
        let node = &mut tree.boxes[index];
        let replace = !Rc::ptr_eq(&node.props, &props);
        if replace {
            let style = tree
                .taffy
                .materialize_style_rc(props.style_rc(), props.calcs());
            tree.taffy.update_style(node.taffy, style);
            tree.taffy.set_natural(node.taffy, props.follow.natural());
        }
        if let Some(parts) = parts {
            let ifc = tree
                .taffy
                .get_node_context_mut(node.taffy)
                .expect("validated inline context");
            if !ifc.reuse_parts(&parts, index, &props) {
                let _ = tree
                    .taffy
                    .set_node_context(node.taffy, Some(Ifc::of_box(parts, index, &props)));
                tree.inline[index] = None;
            }
        }
        if replace {
            tree.unsupported =
                tree.unsupported.saturating_sub(node.props.unsupported) + props.unsupported;
            node.props = props;
            tree.record_node_features(index);
        }
    }
}
