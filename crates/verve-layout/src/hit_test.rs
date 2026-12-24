//! Direct spatial-culling hit testing over [`DisplayList`] without allocating `Vec<Placed>`.

use verve_dom::{NodeId, Rect};

use crate::display_list::{Chunk, DisplayList, PaintItem, meet};
use crate::transform::Affine2D;

type SavedTransform = (Option<[f32; 6]>, Option<(f32, f32)>);

/// Direct spatial-culling hit-test state.
struct HitWalk {
    x: f32,
    y: f32,
    clip: Option<Rect>,
    shift: [f32; 2],
    transform: Option<[f32; 6]>,
    query_pt: Option<(f32, f32)>,
    clips: Vec<Option<Rect>>,
    shifts: Vec<[f32; 2]>,
    transforms: Vec<SavedTransform>,
    top: Option<NodeId>,
}

impl HitWalk {
    fn new(x: f32, y: f32) -> Self {
        Self {
            x,
            y,
            clip: None,
            shift: [0.; 2],
            transform: None,
            query_pt: Some((x, y)),
            clips: Vec::new(),
            shifts: Vec::new(),
            transforms: Vec::new(),
            top: None,
        }
    }

    #[inline]
    fn chunk_may_hit(&self, chunk: &Chunk) -> bool {
        let Some((px, py)) = self.query_pt else {
            return false;
        };
        let Some(bounds) = chunk.bounds else {
            return true;
        };
        let seen = Rect::new(
            bounds.x - self.shift[0],
            bounds.y - self.shift[1],
            bounds.width,
            bounds.height,
        );
        let seen = self.clip.map_or(seen, |clip| meet(clip, seen));
        seen.width > 0. && seen.height > 0. && seen.contains(px, py)
    }

    #[inline]
    fn visit(
        &mut self,
        list: &DisplayList,
        item: &PaintItem,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    ) {
        match item {
            PaintItem::Hitbox { node, bounds, .. } => {
                let Some((px, py)) = self.query_pt else {
                    return;
                };
                let seen = Rect::new(
                    bounds.x - self.shift[0],
                    bounds.y - self.shift[1],
                    bounds.width,
                    bounds.height,
                );
                let seen = self.clip.map_or(seen, |clip| meet(clip, seen));
                if seen.width > 0. && seen.height > 0. && seen.contains(px, py) {
                    self.top = Some(*node);
                }
            }
            PaintItem::PushClip { bounds, .. } => {
                self.clips.push(self.clip);
                let seen = Rect::new(
                    bounds.x - self.shift[0],
                    bounds.y - self.shift[1],
                    bounds.width,
                    bounds.height,
                );
                self.clip = Some(self.clip.map_or(seen, |outer| meet(outer, seen)));
            }
            PaintItem::PopClip => {
                self.clip = self.clips.pop().flatten();
            }
            PaintItem::PushScroll { node } => {
                self.shifts.push(self.shift);
                let offset = offset_of(*node)
                    .or_else(|| list.scrolls.get(node).copied())
                    .unwrap_or([0.; 2]);
                self.shift = [self.shift[0] + offset[0], self.shift[1] + offset[1]];
            }
            PaintItem::PushSticky(spec) => {
                self.shifts.push(self.shift);
                let scroll = offset_of(spec.scroller)
                    .or_else(|| list.scrolls.get(&spec.scroller).copied())
                    .unwrap_or([0.; 2]);
                let delta = spec.shift(scroll);
                self.shift = [self.shift[0] - delta[0], self.shift[1] - delta[1]];
            }
            PaintItem::PopScroll | PaintItem::PopSticky => {
                self.shift = self.shifts.pop().unwrap_or([0.; 2]);
            }
            PaintItem::PushTransform(tf) => {
                self.transforms.push((self.transform, self.query_pt));
                let tshift = list.effect_shift(&tf.scrolls, tf.sticky.as_ref(), offset_of);
                let in_window = Affine2D { m: tf.matrix }.around(-tshift[0], -tshift[1]);
                let combined = match self.transform {
                    Some(prev) => (Affine2D { m: prev } * in_window).m,
                    None => in_window.m,
                };
                self.transform = Some(combined);
                self.query_pt = Affine2D { m: combined }.inverse().map(|inv| {
                    let pt = inv.map_point(self.x, self.y);
                    (pt[0], pt[1])
                });
            }
            PaintItem::PopTransform => {
                (self.transform, self.query_pt) = self
                    .transforms
                    .pop()
                    .unwrap_or((None, Some((self.x, self.y))));
            }
            _ => {}
        }
    }
}

pub(crate) fn hit_test(
    list: &DisplayList,
    x: f32,
    y: f32,
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
) -> Option<NodeId> {
    let mut state = HitWalk::new(x, y);
    let chunks = list.chunks();
    let segs = list.items.segments();
    if !chunks.is_empty() && chunks.len() == segs.len() {
        for (chunk, seg) in chunks.iter().zip(segs.iter()) {
            if chunk.cullable && !state.chunk_may_hit(chunk) {
                continue;
            }
            for item in seg.iter() {
                state.visit(list, item, offset_of);
            }
        }
    } else if chunks.is_empty() {
        for seg in segs {
            for item in seg.iter() {
                state.visit(list, item, offset_of);
            }
        }
    } else {
        let mut chunks_iter = chunks.iter().peekable();
        let mut at = 0;
        while at < list.items.len() {
            while chunks_iter.next_if(|c| c.range.start < at).is_some() {}
            if let Some(chunk) = chunks_iter.next_if(|c| c.range.start == at)
                && chunk.cullable
                && !state.chunk_may_hit(chunk)
            {
                at = chunk.range.end;
                continue;
            }
            if let Some(item) = list.items.get(at) {
                state.visit(list, item, offset_of);
            }
            at += 1;
        }
    }
    state.top
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use verve_dom::{NodeId, Rect};

    use crate::display_list::{Chunk, ChunkId, Cursor, DisplayList, PaintItem, TransformItem};
    use crate::paint_items::PaintItems;
    use crate::transform::Affine2D;

    fn reference_hit_test(
        list: &DisplayList,
        x: f32,
        y: f32,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    ) -> Option<NodeId> {
        list.placed(offset_of).into_iter().rev().find_map(|placed| {
            let hitbox = placed.hitbox()?;
            let (px, py) = match placed.transform {
                Some(m) => {
                    let inv = Affine2D { m }.inverse()?;
                    let pt = inv.map_point(x, y);
                    (pt[0], pt[1])
                }
                None => (x, y),
            };
            hitbox.bounds.contains(px, py).then_some(hitbox.node)
        })
    }

    #[test]
    fn spatial_hit_test_matches_reference_under_scroll_clip_and_transform() {
        let seg0: Arc<[PaintItem]> = Arc::from(vec![
            PaintItem::PushClip {
                bounds: Rect::new(0., 0., 200., 200.),
                radii: [0.; 4],
            },
            PaintItem::PushScroll { node: 10 },
        ]);
        let seg1: Arc<[PaintItem]> = Arc::from(vec![PaintItem::Hitbox {
            node: 1,
            bounds: Rect::new(10., 10., 80., 40.),
            cursor: Cursor::Default,
            app_region: None,
        }]);
        let seg2: Arc<[PaintItem]> = Arc::from(vec![PaintItem::Hitbox {
            node: 2,
            bounds: Rect::new(10., 120., 80., 40.),
            cursor: Cursor::Default,
            app_region: None,
        }]);
        let seg3: Arc<[PaintItem]> = Arc::from(vec![
            PaintItem::PopScroll,
            PaintItem::PopClip,
            PaintItem::PushTransform(Box::new(TransformItem {
                matrix: [1., 0., 0., 1., 50., 20.],
                scrolls: Vec::new(),
                sticky: None,
            })),
        ]);
        let seg4: Arc<[PaintItem]> = Arc::from(vec![PaintItem::Hitbox {
            node: 3,
            bounds: Rect::new(10., 10., 40., 40.),
            cursor: Cursor::Default,
            app_region: None,
        }]);
        let seg5: Arc<[PaintItem]> = Arc::from(vec![PaintItem::PopTransform]);

        let mk_chunk = |node: NodeId, range, bounds, cullable| Chunk {
            id: ChunkId {
                node,
                phase: 0,
                ordinal: 0,
            },
            revision: 1,
            range,
            bounds,
            cullable,
            skip_safe: false,
            entry: Arc::default(),
        };
        let list = DisplayList {
            items: PaintItems::from_segments(vec![seg0, seg1, seg2, seg3, seg4, seg5]),
            chunks: Arc::new(vec![
                mk_chunk(10, 0..2, None, false),
                mk_chunk(1, 2..3, Some(Rect::new(10., 10., 80., 40.)), true),
                mk_chunk(2, 3..4, Some(Rect::new(10., 120., 80., 40.)), true),
                mk_chunk(11, 4..7, None, false),
                mk_chunk(3, 7..8, Some(Rect::new(10., 10., 40., 40.)), true),
                mk_chunk(12, 8..9, None, false),
            ]),
            ..DisplayList::default()
        };
        let scroll = |id: NodeId| (id == 10).then_some([0., 100.]);
        for &(x, y) in &[
            (20., 30.),
            (70., 40.),
            (70., 140.),
            (250., 250.),
            (5., 5.),
            (95., 55.),
        ] {
            assert_eq!(
                list.hit_test(x, y, &scroll),
                reference_hit_test(&list, x, y, &scroll),
                "mismatch at ({x}, {y})"
            );
        }
    }
}
