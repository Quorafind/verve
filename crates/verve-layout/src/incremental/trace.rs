use verve_dom::{Changes, NodeId, Snapshot};

use super::{Step, is_text, same_but_style};
use crate::impact::Impact;

impl Step {
    /// 仅在显式诊断时检查增量更新的原因，不记录页面内容或节点标识。
    pub(crate) fn trace_update(&self, old: &Snapshot, new: &Snapshot, changes: &Changes) {
        let (name, looks, holders, restyles) = match self {
            Self::Skip => return,
            Self::Full => ("full", 0, 0, 0),
            Self::Subtree(_) => ("subtree", 0, 0, 0),
            Self::Paint(_) => return,
            Self::Holders(nodes) => ("inline", 0, nodes.len(), 0),
            Self::Patch {
                looks,
                holders,
                restyles,
            } => ("patch", looks.len(), holders.len(), restyles.len()),
        };
        let mut text = 0;
        let mut attrs = 0;
        for &id in &changes.nodes {
            if is_text(old, id) || is_text(new, id) {
                text += 1;
            } else if !same_but_style(old, new, id) {
                attrs += 1;
            }
        }
        let mut geometry = 0;
        let mut paint = 0;
        let mut composite = 0;
        for &id in &changes.restyled {
            match Impact::between(old.styles.style(id), new.styles.style(id)) {
                Impact::Layout => {
                    geometry += 1;
                    if geometry == 1 && !matches!(self, Self::Full) {
                        trace_first_layout_change(old, new, id);
                    }
                }
                Impact::Paint => paint += 1,
                Impact::Composite => composite += 1,
                Impact::None => {}
            }
        }
        crate::trace::instant(
            "update",
            name,
            &[
                ("looks", looks as u64),
                ("holders", holders as u64),
                ("restyles", restyles as u64),
                ("text_nodes", text),
                ("content", attrs),
                ("layout_changes", geometry),
                ("paint_changes", paint),
                ("opacity_changes", composite),
            ],
        );
    }
}

/// 每批仅抽样首项几何变更。只记录固定的 CSS 属性名，不记录网页内容、节点或值。
fn trace_first_layout_change(old: &Snapshot, new: &Snapshot, id: NodeId) {
    let (Some(before), Some(after)) = (old.styles.style(id), new.styles.style(id)) else {
        return;
    };
    before.for_each_plain_diff(after, |name| {
        if Impact::of(name) != Impact::Layout {
            return true;
        }
        let label = verve_dom::css::property_label(name).unwrap_or("other");
        crate::trace::instant("layout.first_property", label, &[]);
        false
    });
}
