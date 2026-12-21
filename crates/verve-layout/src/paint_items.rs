//! Segmented copy-on-write storage for [`crate::DisplayList::items`].
//!
//! Lists built by the engine keep one `Arc<[PaintItem]>` per chunk so chunk-level repaints
//! (`chunks::splice`, `repaint_canvases`, animated frame updates) clone only `O(chunks)` handles
//! instead of copying every `PaintItem` in the page.

use std::sync::Arc;

use crate::display_list::PaintItem;

/// Shared, optionally chunk-segmented list of [`PaintItem`]s.
#[derive(Clone, Debug, Default)]
pub struct PaintItems {
    segments: Arc<Vec<Arc<[PaintItem]>>>,
    total: usize,
}

impl PaintItems {
    /// Constructs a segmented item list from per-chunk slices.
    pub(crate) fn from_segments(segments: Vec<Arc<[PaintItem]>>) -> Self {
        let total = segments.iter().map(|s| s.len()).sum();
        Self {
            segments: Arc::new(segments),
            total,
        }
    }

    /// Total number of [`PaintItem`]s across all segments.
    #[inline]
    pub fn len(&self) -> usize {
        self.total
    }

    /// Whether the list holds no items.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }

    /// Whether `self` and `other` point to the exact same segment table allocation.
    #[inline]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.segments, &other.segments)
    }

    /// Underlying per-chunk slices.
    #[inline]
    pub(crate) fn segments(&self) -> &[Arc<[PaintItem]>] {
        &self.segments
    }

    /// Iterates every [`PaintItem`] in paint order.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = &PaintItem> + '_ {
        self.segments.iter().flat_map(|seg| seg.iter())
    }

    /// Looks up the first item, if any.
    #[inline]
    pub fn first(&self) -> Option<&PaintItem> {
        self.get(0)
    }

    /// Looks up a single item by its flat index across segments.
    pub fn get(&self, mut index: usize) -> Option<&PaintItem> {
        for seg in self.segments.iter() {
            if index < seg.len() {
                return Some(&seg[index]);
            }
            index -= seg.len();
        }
        None
    }

    /// Copies all items into a contiguous `Vec` (primarily for tests and rare full rewrites).
    pub fn to_vec(&self) -> Vec<PaintItem> {
        let mut out = Vec::with_capacity(self.total);
        for seg in self.segments.iter() {
            out.extend_from_slice(seg);
        }
        out
    }

    /// Mutates the item at flat `index` in place via copy-on-write on its owning segment only.
    pub fn mutate_at(&mut self, mut index: usize, f: impl FnOnce(&mut PaintItem)) -> bool {
        let mut target = None;
        for (seg_idx, seg) in self.segments.iter().enumerate() {
            if index < seg.len() {
                target = Some((seg_idx, index));
                break;
            }
            index -= seg.len();
        }
        let Some((seg_idx, local)) = target else {
            return false;
        };
        let segs = Arc::make_mut(&mut self.segments);
        let mut owned = segs[seg_idx].to_vec();
        f(&mut owned[local]);
        segs[seg_idx] = Arc::from(owned);
        true
    }
}

impl From<Vec<PaintItem>> for PaintItems {
    fn from(items: Vec<PaintItem>) -> Self {
        if items.is_empty() {
            Self::default()
        } else {
            let total = items.len();
            let seg: Arc<[PaintItem]> = Arc::from(items);
            Self {
                segments: Arc::new(vec![seg]),
                total,
            }
        }
    }
}

impl From<Arc<Vec<PaintItem>>> for PaintItems {
    fn from(items: Arc<Vec<PaintItem>>) -> Self {
        match Arc::try_unwrap(items) {
            Ok(owned) => Self::from(owned),
            Err(shared) => Self::from((*shared).clone()),
        }
    }
}

impl std::ops::Index<usize> for PaintItems {
    type Output = PaintItem;

    fn index(&self, index: usize) -> &Self::Output {
        self.get(index).expect("PaintItems index out of bounds")
    }
}

impl PartialEq for PaintItems {
    fn eq(&self, other: &Self) -> bool {
        if self.total != other.total {
            return false;
        }
        if Arc::ptr_eq(&self.segments, &other.segments) {
            return true;
        }
        if self.segments.len() == other.segments.len()
            && self
                .segments
                .iter()
                .zip(other.segments.iter())
                .all(|(a, b)| a.len() == b.len())
        {
            return self
                .segments
                .iter()
                .zip(other.segments.iter())
                .all(|(a, b)| Arc::ptr_eq(a, b) || a.as_ref() == b.as_ref());
        }
        self.iter().eq(other.iter())
    }
}

/// Sets the frame a picture item shows to what `frame_of` says of its key.
pub(crate) fn reframe(
    item: &mut PaintItem,
    frame_of: &dyn Fn(crate::display_list::ImageKey) -> Option<u32>,
) -> bool {
    let mut changed = false;
    match item {
        PaintItem::Image { image, frame, .. } => {
            if let Some(at) = frame_of(*image)
                && *frame != at
            {
                *frame = at;
                changed = true;
            }
        }
        PaintItem::Box(item) => item.extra_fills_mut().iter_mut().for_each(|fill| {
            if let crate::display_list::Fill::Picture { image, frame, .. } = fill
                && let Some(at) = frame_of(*image)
                && *frame != at
            {
                *frame = at;
                changed = true;
            }
        }),
        _ => {}
    }
    changed
}

pub(crate) fn segment_needs_reframe(
    seg: &[PaintItem],
    frames: &std::collections::HashMap<crate::display_list::ImageKey, u32>,
) -> bool {
    seg.iter().any(|item| match item {
        PaintItem::Image { image, frame, .. } => frames.get(image).is_some_and(|&at| at != *frame),
        PaintItem::Box(item) => item.extra_fills().iter().any(|fill| {
            matches!(
                fill,
                crate::display_list::Fill::Picture { image, frame, .. }
                    if frames.get(image).is_some_and(|&at| at != *frame)
            )
        }),
        _ => false,
    })
}
