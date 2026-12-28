//! 一个分屏组只占一个滚动行。页面焦点和分栏宽度不会改变该行的位置或各段宽度。
use super::{GUTTER, TabInfo, Tabs, Tier};
use crate::workspace::{FolderNode, Split};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitRow {
    indices: [usize; Split::LIMIT],
    len: u8,
    indent: u8,
    anchor_slot: u8,
}

impl SplitRow {
    pub fn members(&self) -> &[usize] {
        &self.indices[..usize::from(self.len)]
    }

    pub fn indent(&self) -> f32 {
        f32::from(self.indent)
    }

    /// 组内拖动只改变左右顺序，滚动位置由组在原列表中替换的那一行决定。
    pub fn anchor(&self) -> Option<usize> {
        self.members().get(usize::from(self.anchor_slot)).copied()
    }

    pub fn cell_width(&self, sidebar_width: f32) -> f32 {
        let cells = f32::from(self.len);
        let inner = sidebar_width - 2. * GUTTER - self.indent() - 4.;
        ((inner - (cells - 1.)) / cells).max(1.)
    }

    pub fn show_icon(&self, sidebar_width: f32) -> bool {
        self.cell_width(sidebar_width) >= 76.
    }

    pub fn active(&self, tabs: &Tabs<'_, impl TabInfo>) -> bool {
        self.members().iter().any(|&i| tabs.sidebar_active(i))
    }
}

impl<T: TabInfo> Tabs<'_, T> {
    /// 优先替换侧栏里第一条可见成员，避免折叠一个目录连同其它目录的入口一起隐藏。
    /// 所有普通成员均折叠时，激活或 Peek 仍可经 append_folders 临时展示锚点。
    pub(crate) fn split_row(&self, order: &[FolderNode<'_>]) -> Option<SplitRow> {
        let space = self.workspace.current();
        let panes = &space.split.panes;
        if !(2..=Split::LIMIT).contains(&panes.len()) {
            return None;
        }
        let mut row = SplitRow {
            indices: [0; Split::LIMIT],
            len: panes.len() as u8,
            indent: 0,
            anchor_slot: u8::MAX,
        };
        let mut anchor = None;
        for (slot, pane) in panes.iter().enumerate() {
            let index = self.scoped_index(pane.id)?;
            if row.indices[..slot].contains(&index) {
                return None;
            }
            row.indices[slot] = index;
            let (hidden, position, indent) = match self.tabs[index].meta().tier {
                Tier::Pinned(None) => (false, 0, 0),
                Tier::Pinned(Some(id)) => {
                    let at = order.iter().position(|node| node.folder.id == id)?;
                    let hidden = order[..=at]
                        .iter()
                        .any(|node| node.end > at && node.folder.collapsed);
                    (hidden, at + 1, (12 * (1 + order[at].depth)) as u8)
                }
                Tier::Today => (false, order.len() + 1, 0),
                Tier::Favorite(_) => continue,
                Tier::Peek { .. } => return None,
            };
            let rank = (hidden, position, index);
            if anchor.is_none_or(|old| rank < old) {
                anchor = Some(rank);
                row.anchor_slot = slot as u8;
                row.indent = indent;
            }
        }
        Some(row)
    }
}
