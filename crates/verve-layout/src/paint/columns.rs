use verve_dom::Rect;

use super::Painter;
use crate::display_list::{Border, BoxItem, PaintItem};

impl Painter<'_> {
    /// Draws CSS Multi-column `column-rule` vertical separators centered inside each column gap.
    pub(super) fn paint_column_rules(&mut self, index: usize) {
        let node = &self.tree.boxes[index];
        if !node.props.hides_content()
            && let Some(mc) = node.props.multicol()
            && mc.rule_width > 0.
            && mc.rule_style != crate::display_list::BorderLine::None
            && mc.rule_color[3] > 0.
        {
            self.draw_column_rules(index, self.placed.paint_rect[index], mc);
        }
    }

    fn draw_column_rules(&mut self, index: usize, rect: Rect, mc: crate::props_anchor::MultiCol) {
        let taffy_node = self.tree.boxes[index].taffy;
        let Some((cols, _)) = self.tree.taffy.grid_tracks(taffy_node) else {
            return;
        };
        let cols = &cols.sizes;
        if cols.len() < 2 {
            return;
        }
        let [bt, _, bb, bl] = self.laid.border[index];
        let [pt, _, pb, pl] = self.laid.padding[index];
        let content_y = rect.y + bt + pt;
        let content_h = (rect.height - bt - bb - pt - pb).max(0.);
        if content_h <= 0. {
            return;
        }
        let mut x = rect.x + bl + pl;
        let node_id = self.tree.boxes[index].node;
        for col_w in &cols[..cols.len() - 1] {
            let rule_x = x + col_w + (mc.gap - mc.rule_width) * 0.5;
            let rule_rect = Rect::new(rule_x, content_y, mc.rule_width, content_h);
            let rule_border = Border {
                widths: [0., 0., 0., mc.rule_width],
                colors: [mc.rule_color; 4],
                styles: [
                    crate::display_list::BorderLine::None,
                    crate::display_list::BorderLine::None,
                    crate::display_list::BorderLine::None,
                    mc.rule_style,
                ],
            };
            self.items
                .push(PaintItem::Box(Box::new(BoxItem::from_solid_and_parts(
                    node_id,
                    rule_rect,
                    [0.; 4],
                    None,
                    [0.; 4],
                    Vec::new(),
                    Vec::new(),
                    rule_border,
                    Vec::new(),
                ))));
            x += col_w + mc.gap;
        }
    }
}
