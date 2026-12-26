use super::{LayoutTree, NodeId, Position, Rect};

impl<NodeContext> LayoutTree<NodeContext> {
    pub(crate) fn watch_grid_area(&mut self, node: NodeId) {
        self.grid_areas.entry(usize::from(node) as u32).or_default();
    }

    pub(super) fn record_grid_area(&mut self, node: NodeId, area: Rect<f32>) {
        let index = usize::from(node);
        if self.nodes[index].style.position == Position::Absolute {
            self.grid_areas.insert(index as u32, Some(area));
        } else if let Some(slot) = self.grid_areas.get_mut(&(index as u32)) {
            *slot = Some(area);
        }
    }

    fn grid_area(&self, node: NodeId) -> Option<Rect<f32>> {
        *self.grid_areas.get(&(usize::from(node) as u32))?
    }

    pub(crate) fn abspos_grid_area_origin(&self, node: NodeId) -> Option<[f32; 2]> {
        let area = self.grid_area(node)?;
        Some([area.left, area.top])
    }

    pub(crate) fn grid_area_size(&self, node: NodeId) -> Option<[f32; 2]> {
        let area = self.grid_area(node)?;
        Some([
            (area.right - area.left).max(0.),
            (area.bottom - area.top).max(0.),
        ])
    }
}
