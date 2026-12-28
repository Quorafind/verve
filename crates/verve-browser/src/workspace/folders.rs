//! 文件夹保持扁平存储，父子关系仅依赖同一空间内的稳定 ID。
use super::{Folder, Space, Workspace, clean_name};
use std::collections::HashMap;

const MAX_LEVELS: usize = 4;

pub(crate) struct FolderNode<'a> {
    pub index: usize,
    pub folder: &'a Folder,
    pub depth: usize,
    /// 先序遍历中整个子树的右开边界。
    pub end: usize,
}

impl Space {
    /// 每次按原有同级顺序建立索引。无根的环和跨空间引用无法从根到达。
    pub(crate) fn folder_order(&self) -> Option<Vec<FolderNode<'_>>> {
        let mut children = HashMap::<_, Vec<_>>::new();
        // 从每组末尾弹出，因此倒序入栈。
        for (index, folder) in self.folders.iter().enumerate().rev() {
            children.entry(folder.parent).or_default().push(index);
        }
        let mut order = Vec::with_capacity(self.folders.len());
        let mut stack = Vec::new();
        let mut parent = None;
        loop {
            if let Some(index) = children.get_mut(&parent).and_then(|v| v.pop()) {
                if stack.len() >= MAX_LEVELS {
                    return None;
                }
                let folder = &self.folders[index];
                let at = order.len();
                order.push(FolderNode {
                    index,
                    folder,
                    depth: stack.len(),
                    end: 0,
                });
                stack.push(at);
                parent = Some(folder.id);
            } else if let Some(at) = stack.pop() {
                let end = order.len();
                order[at].end = end;
                parent = order[at].folder.parent;
            } else {
                break;
            }
        }
        (order.len() == self.folders.len()).then_some(order)
    }

    fn depth(&self, mut id: u64) -> Option<usize> {
        for depth in 0..MAX_LEVELS {
            let folder = self.folders.iter().find(|f| f.id == id)?;
            match folder.parent {
                None => return Some(depth),
                Some(parent) => id = parent,
            }
        }
        None
    }

    pub fn folder_depth(&self, id: u64) -> usize {
        self.depth(id).unwrap_or_default()
    }

    pub(crate) fn can_add_subfolder(&self, id: u64) -> bool {
        self.depth(id).is_some_and(|depth| depth + 1 < MAX_LEVELS)
    }

    /// 命令栏和执行端使用同一组候选。整棵子树必须放得下，且不能移入自身。
    pub(crate) fn folder_targets(&self, id: u64) -> Vec<Option<u64>> {
        let Some(order) = self.folder_order() else {
            return Vec::new();
        };
        let Some(at) = order.iter().position(|node| node.folder.id == id) else {
            return Vec::new();
        };
        let source = &order[at];
        let subtree = at..source.end;
        let levels = order[subtree.clone()]
            .iter()
            .map(|node| node.depth - source.depth + 1)
            .max()
            .unwrap_or(1);
        let mut targets = Vec::new();
        if source.folder.parent.is_some() {
            targets.push(None);
        }
        for (i, node) in order.iter().enumerate() {
            if !subtree.contains(&i)
                && Some(node.folder.id) != source.folder.parent
                && node.depth + levels < MAX_LEVELS
            {
                targets.push(Some(node.folder.id));
            }
        }
        targets
    }

    pub fn move_folder(&mut self, id: u64, parent: Option<u64>) -> bool {
        if !self.folder_targets(id).contains(&parent) {
            return false;
        }
        let Some(folder) = self.folders.iter_mut().find(|f| f.id == id) else {
            return false;
        };
        folder.parent = parent;
        if let Some(parent) = parent {
            self.expand_folder_path(parent);
        }
        true
    }

    pub(crate) fn expand_folder_path(&mut self, mut id: u64) {
        for _ in 0..MAX_LEVELS {
            let Some(folder) = self.folders.iter_mut().find(|f| f.id == id) else {
                break;
            };
            folder.collapsed = false;
            let Some(parent) = folder.parent else {
                break;
            };
            id = parent;
        }
    }
}

impl Workspace {
    pub fn create_subfolder(&mut self, parent: u64, name: &str) -> Option<u64> {
        let name = clean_name(name);
        if name.is_empty() || !self.current().can_add_subfolder(parent) {
            return None;
        }
        let id = self.next_id();
        let space = self.current_mut();
        space.expand_folder_path(parent);
        space.folders.push(Folder {
            id,
            name,
            collapsed: false,
            parent: Some(parent),
        });
        Some(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_validate_the_whole_subtree_and_reveal_the_target() {
        let mut w = Workspace::default();
        let a = w.create_folder("A".into());
        let b = w.create_folder("B".into());
        let child = w.create_subfolder(a, "Child").unwrap();
        let leaf = w.create_subfolder(child, "Leaf").unwrap();
        let nested = w.create_subfolder(b, "Nested").unwrap();
        assert!(!w.current_mut().move_folder(a, Some(a)));
        assert!(!w.current_mut().move_folder(a, Some(leaf)));
        assert!(!w.current_mut().move_folder(a, Some(nested)));
        assert!(!w.current_mut().move_folder(a, Some(999)));
        w.current_mut().folders[1].collapsed = true;
        assert!(w.current_mut().move_folder(a, Some(b)));
        assert!(!w.current().folders[1].collapsed);
        assert_eq!(w.current().folder_depth(leaf), 3);
        assert_eq!(w.create_subfolder(leaf, "Too deep"), None);
        assert_eq!(w.create_subfolder(a, " \n "), None);
        assert!(w.current_mut().move_folder(a, None));
        assert_eq!(w.current().folder_depth(leaf), 2);
        w.active = w.create_space("Shared".into(), Some(w.current().profile));
        let other = w.create_folder("Other".into());
        assert!(!w.current_mut().move_folder(other, Some(a)));
        assert!(!w.current_mut().move_folder(child, None));
        assert_eq!(w.create_subfolder(a, "Foreign"), None);
    }
}
