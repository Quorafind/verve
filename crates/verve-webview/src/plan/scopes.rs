//! The effects a plan's commands are drawn in (masks, a filter, an opacity group, a blend
//! mode, a rounded clip, a transform, a text clip), opened and closed as the items that ask
//! for them come and go.

use std::sync::Arc;

use verve_dom::Rect;
use verve_layout::{BlendMode, FilterOp, Placed, PlacedMask};

use super::{
    Command, MaskPlan, Shape, TextClipPlan, end_mask, mask_plan, plain_cmd, text_clip_plan,
};

pub(super) struct EffectScopes {
    masks: Vec<usize>,
    mask_scratch: Vec<usize>,
    filter: Option<(Rect, Vec<FilterOp>)>,
    opacity_group: Option<(usize, f32)>,
    blend: BlendMode,
    rounded_clip: Option<(Rect, [f32; 4])>,
    transform: Option<[f32; 6]>,
    text_clip: Option<Arc<TextClipPlan>>,
}

struct ScopeTargets {
    filter: Option<(Rect, Vec<FilterOp>)>,
    opacity_group: Option<(usize, f32)>,
    blend: BlendMode,
    rounded_clip: Option<(Rect, [f32; 4])>,
    transform: Option<[f32; 6]>,
    text_clip: Option<TextClipPlan>,
}

impl EffectScopes {
    pub(super) fn new() -> Self {
        Self {
            masks: Vec::new(),
            mask_scratch: Vec::new(),
            filter: None,
            opacity_group: None,
            blend: BlendMode::Normal,
            rounded_clip: None,
            transform: None,
            text_clip: None,
        }
    }

    #[inline]
    pub(super) fn is_plain(&self) -> bool {
        self.masks.is_empty()
            && self.filter.is_none()
            && self.opacity_group.is_none()
            && self.blend == BlendMode::Normal
            && self.rounded_clip.is_none()
            && self.transform.is_none()
            && self.text_clip.is_none()
    }

    #[inline]
    pub(super) fn placed_is_plain(placed: &Placed<'_>, want_opacity: Option<(usize, f32)>) -> bool {
        placed.mask.is_none()
            && placed.filter.is_none()
            && want_opacity.is_none()
            && placed.blend_mode == BlendMode::Normal
            && placed.rounded_clip.is_none()
            && placed.transform.is_none()
            && placed.text_clip.is_none()
    }

    pub(super) fn sync(
        &mut self,
        placed: &Placed<'_>,
        want_opacity: Option<(usize, f32)>,
        all_masks: &[PlacedMask<'_>],
        made: &mut [Option<Arc<MaskPlan>>],
        commands: &mut Vec<Command>,
    ) {
        self.mask_scratch.clear();
        let mut at = placed.mask;
        while let Some(id) = at {
            self.mask_scratch.push(id);
            at = all_masks[id].parent;
        }
        self.mask_scratch.reverse();
        let targets = ScopeTargets {
            filter: placed.filter.map(|(b, f)| (b, f.to_vec())),
            opacity_group: want_opacity,
            blend: placed.blend_mode,
            rounded_clip: placed.rounded_clip,
            transform: placed.transform,
            text_clip: placed
                .text_clip
                .map(|(bounds, fills)| text_clip_plan(bounds, fills, placed.opacity)),
        };
        let shared = self
            .masks
            .iter()
            .zip(&self.mask_scratch)
            .take_while(|(a, b)| a == b)
            .count();
        let masks_changed = shared < self.masks.len() || shared < self.mask_scratch.len();
        let filter_changed = masks_changed || self.filter != targets.filter;
        let opacity_changed = filter_changed || self.opacity_group != targets.opacity_group;
        let blend_changed = opacity_changed || self.blend != targets.blend;
        let rclip_changed = blend_changed || self.rounded_clip != targets.rounded_clip;
        let transform_changed = rclip_changed || self.transform != targets.transform;
        let text_clip_changed =
            transform_changed || self.text_clip.as_deref() != targets.text_clip.as_ref();
        self.close_changed(
            [
                text_clip_changed,
                transform_changed,
                rclip_changed,
                blend_changed,
                opacity_changed,
                filter_changed,
                masks_changed,
            ],
            shared,
            commands,
        );
        let extra = std::mem::take(&mut self.mask_scratch);
        self.open_changed(
            masks_changed,
            &extra[shared..],
            all_masks,
            made,
            targets,
            commands,
        );
        self.mask_scratch = extra;
    }

    fn close_changed(&mut self, changed: [bool; 7], shared: usize, commands: &mut Vec<Command>) {
        let [text_clip, transform, rclip, blend, opacity, filter, masks] = changed;
        if text_clip && self.text_clip.take().is_some() {
            commands.push(plain_cmd(Shape::TextClipEnd));
        }
        if transform && self.transform.take().is_some() {
            commands.push(plain_cmd(Shape::TransformEnd));
        }
        if rclip && self.rounded_clip.take().is_some() {
            commands.push(plain_cmd(Shape::RoundedClipEnd));
        }
        if blend && self.blend != BlendMode::Normal {
            commands.push(plain_cmd(Shape::BlendEnd));
            self.blend = BlendMode::Normal;
        }
        if opacity && self.opacity_group.take().is_some() {
            commands.push(plain_cmd(Shape::OpacityEnd));
        }
        if filter && self.filter.take().is_some() {
            commands.push(plain_cmd(Shape::FilterEnd));
        }
        if masks {
            for _ in shared..self.masks.len() {
                commands.push(end_mask());
            }
            self.masks.truncate(shared);
        }
    }

    fn open_changed(
        &mut self,
        masks_changed: bool,
        extra_masks: &[usize],
        all_masks: &[PlacedMask<'_>],
        made: &mut [Option<Arc<MaskPlan>>],
        targets: ScopeTargets,
        commands: &mut Vec<Command>,
    ) {
        if masks_changed {
            for &id in extra_masks {
                let plan = made[id].get_or_insert_with(|| Arc::new(mask_plan(&all_masks[id])));
                commands.push(Command {
                    clip: None,
                    shape: Shape::MaskBegin(Arc::clone(plan)),
                });
                self.masks.push(id);
            }
        }
        if let Some((bounds, filters)) = targets.filter
            && self.filter.is_none()
        {
            commands.push(plain_cmd(Shape::FilterBegin {
                bounds,
                filters: filters.clone(),
            }));
            self.filter = Some((bounds, filters));
        }
        if let Some((id, alpha)) = targets.opacity_group
            && self.opacity_group.is_none()
        {
            commands.push(plain_cmd(Shape::OpacityBegin(alpha)));
            self.opacity_group = Some((id, alpha));
        }
        if targets.blend != BlendMode::Normal && self.blend == BlendMode::Normal {
            commands.push(plain_cmd(Shape::BlendBegin(targets.blend)));
            self.blend = targets.blend;
        }
        if let Some((bounds, radii)) = targets.rounded_clip
            && self.rounded_clip.is_none()
        {
            commands.push(plain_cmd(Shape::RoundedClipBegin { bounds, radii }));
            self.rounded_clip = Some((bounds, radii));
        }
        if let Some(matrix) = targets.transform
            && self.transform.is_none()
        {
            commands.push(plain_cmd(Shape::TransformBegin(matrix)));
            self.transform = Some(matrix);
        }
        if let Some(plan) = targets.text_clip
            && self.text_clip.is_none()
        {
            let arc = Arc::new(plan);
            commands.push(plain_cmd(Shape::TextClipBegin(Arc::clone(&arc))));
            self.text_clip = Some(arc);
        }
    }

    pub(super) fn close_all(&self, commands: &mut Vec<Command>) {
        if self.text_clip.is_some() {
            commands.push(plain_cmd(Shape::TextClipEnd));
        }
        if self.transform.is_some() {
            commands.push(plain_cmd(Shape::TransformEnd));
        }
        if self.rounded_clip.is_some() {
            commands.push(plain_cmd(Shape::RoundedClipEnd));
        }
        if self.blend != BlendMode::Normal {
            commands.push(plain_cmd(Shape::BlendEnd));
        }
        if self.opacity_group.is_some() {
            commands.push(plain_cmd(Shape::OpacityEnd));
        }
        if self.filter.is_some() {
            commands.push(plain_cmd(Shape::FilterEnd));
        }
        for _ in &self.masks {
            commands.push(end_mask());
        }
    }
}
