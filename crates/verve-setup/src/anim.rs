//! Native SMIL keyframe sampler & `resvg` rasterizer for Verve's original brand animations:
//! - `verve-intro-short.svg` (1.5s opening bounce with V-stroke growth & squash-and-stretch dot)
//! - `verve-loading.svg` (1.2s / 48-frame looping loading animation)
//! - `verve-shape-squircle.svg` (static finished mark)

use std::ops::Range;
use std::sync::LazyLock;

use resvg::usvg;
use tiny_skia::{Pixmap, Transform};

const STATIC_SVG: &str = include_str!("../../../assets/verve-icons/verve-shape-squircle.svg");
const INTRO_SVG: &str = include_str!("../../../assets/verve-icons/verve-intro-short.svg");
const LOADING_SVG: &str = include_str!("../../../assets/verve-icons/verve-loading.svg");

pub const INTRO_DURATION_SECS: f32 = 1.5;
pub const LOADING_DURATION_SECS: f32 = 1.2;
pub const INTRO_FRAMES: usize = 60;
pub const LOADING_FRAMES: usize = 48;

enum TrackValues {
    Discrete(Vec<String>),
    Numeric(Vec<f32>),
}

struct Track {
    times: Vec<f32>,
    values: TrackValues,
}

impl Track {
    fn sample(&self, t: f32) -> String {
        let t = t.clamp(0.0, 1.0);
        match &self.values {
            TrackValues::Discrete(vals) => {
                if vals.is_empty() {
                    return String::new();
                }
                let idx = self.times.partition_point(|&k| k <= t).saturating_sub(1);
                vals[idx.min(vals.len() - 1)].clone()
            }
            TrackValues::Numeric(nums) => {
                if nums.is_empty() {
                    return "1".to_owned();
                }
                if t <= self.times[0] {
                    return format!("{:.4}", nums[0]);
                }
                let last = self.times.len() - 1;
                if t >= self.times[last] {
                    return format!("{:.4}", nums[last]);
                }
                let b = self.times.partition_point(|&k| k <= t).clamp(1, last);
                let a = b - 1;
                let span = (self.times[b] - self.times[a]).max(1e-6);
                let frac = ((t - self.times[a]) / span).clamp(0.0, 1.0);
                let val = nums[a] + (nums[b] - nums[a]) * frac;
                format!("{val:.4}")
            }
        }
    }
}

enum EditKind {
    Remove,
    ReplaceAttr(Track),
    InsertScaleAttr(Track),
}

struct Edit {
    range: Range<usize>,
    kind: EditKind,
}

struct SmilTemplate {
    source: &'static str,
    edits: Vec<Edit>,
}

impl SmilTemplate {
    fn parse(source: &'static str) -> Self {
        let doc = roxmltree::Document::parse(source).expect("bundled Verve SVG must parse");
        let mut edits = Vec::new();
        for node in doc.descendants() {
            if node.has_tag_name("animate") {
                let Some(attr) = node.attribute("attributeName") else {
                    continue;
                };
                let Some(parent) = node.parent_element() else {
                    continue;
                };
                let Some(target) = parent.attribute_node(attr) else {
                    continue;
                };
                let Some(track) = parse_track(node, attr == "d") else {
                    continue;
                };
                edits.push(Edit {
                    range: target.range_value(),
                    kind: EditKind::ReplaceAttr(track),
                });
                edits.push(Edit {
                    range: node.range(),
                    kind: EditKind::Remove,
                });
            } else if node.has_tag_name("animateTransform")
                && node.attribute("type") == Some("scale")
            {
                let Some(parent) = node.parent_element() else {
                    continue;
                };
                let Some(track) = parse_track(node, false) else {
                    continue;
                };
                // Insert ` transform="scale(...)"` right before the `>` of the parent `<g>` tag.
                let parent_start = parent.range().start;
                if let Some(rel_close) = source[parent_start..].find('>') {
                    let insert_at = parent_start + rel_close;
                    edits.push(Edit {
                        range: insert_at..insert_at,
                        kind: EditKind::InsertScaleAttr(track),
                    });
                }
                edits.push(Edit {
                    range: node.range(),
                    kind: EditKind::Remove,
                });
            }
        }
        edits.sort_by_key(|e| (e.range.start, e.range.end));
        Self { source, edits }
    }

    fn svg_at(&self, t: f32) -> String {
        let mut out = String::with_capacity(self.source.len());
        let mut cursor = 0usize;
        for edit in &self.edits {
            if edit.range.start < cursor {
                continue;
            }
            out.push_str(&self.source[cursor..edit.range.start]);
            match &edit.kind {
                EditKind::Remove => {}
                EditKind::ReplaceAttr(track) => out.push_str(&track.sample(t)),
                EditKind::InsertScaleAttr(track) => {
                    out.push_str(" transform=\"scale(");
                    out.push_str(&track.sample(t));
                    out.push_str(")\"");
                }
            }
            cursor = edit.range.end;
        }
        out.push_str(&self.source[cursor..]);
        out
    }
}

fn parse_track(node: roxmltree::Node<'_, '_>, discrete: bool) -> Option<Track> {
    let times: Vec<f32> = node
        .attribute("keyTimes")?
        .split(';')
        .filter_map(|s| s.trim().parse::<f32>().ok())
        .collect();
    let raw_vals: Vec<&str> = node.attribute("values")?.split(';').collect();
    if times.len() != raw_vals.len() || times.is_empty() {
        return None;
    }
    let values = if discrete {
        TrackValues::Discrete(raw_vals.into_iter().map(str::to_owned).collect())
    } else {
        let nums: Vec<f32> = raw_vals
            .into_iter()
            .filter_map(|s| s.trim().parse::<f32>().ok())
            .collect();
        if nums.len() != times.len() {
            return None;
        }
        TrackValues::Numeric(nums)
    };
    Some(Track { times, values })
}

static INTRO_TEMPLATE: LazyLock<SmilTemplate> = LazyLock::new(|| SmilTemplate::parse(INTRO_SVG));
static LOADING_TEMPLATE: LazyLock<SmilTemplate> =
    LazyLock::new(|| SmilTemplate::parse(LOADING_SVG));

fn rasterize_svg(svg: &str, side_px: u32) -> Option<Pixmap> {
    let side = side_px.max(1);
    let opts = usvg::Options::default();
    let tree = usvg::Tree::from_str(svg, &opts).ok()?;
    let size = tree.size();
    let sx = side as f32 / size.width().max(1.0);
    let sy = side as f32 / size.height().max(1.0);
    let mut pixmap = Pixmap::new(side, side)?;
    resvg::render(&tree, Transform::from_scale(sx, sy), &mut pixmap.as_mut());
    Some(pixmap)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrandMotion {
    Static,
    /// `0.0..=1.0` progress across the 1.5s intro animation.
    Intro(u16),
    /// `0..LOADING_FRAMES` frame index across the 1.2s loading loop.
    Loading(usize),
}

/// DPI-aware lazy raster cache for Verve's intro, loading, and static brand marks.
pub struct BrandAnimator {
    side_px: u32,
    static_mark: Option<Pixmap>,
    intro_frames: Vec<Option<Pixmap>>,
    loading_frames: Vec<Option<Pixmap>>,
}

impl BrandAnimator {
    pub fn new(side_px: u32) -> Self {
        Self {
            side_px: side_px.max(16),
            static_mark: None,
            intro_frames: vec![None; INTRO_FRAMES],
            loading_frames: vec![None; LOADING_FRAMES],
        }
    }

    pub fn set_size(&mut self, side_px: u32) {
        let next = side_px.max(16);
        if self.side_px != next {
            *self = Self::new(next);
        }
    }

    pub fn frame(&mut self, motion: BrandMotion) -> Option<&Pixmap> {
        match motion {
            BrandMotion::Static => {
                if self.static_mark.is_none() {
                    self.static_mark = rasterize_svg(STATIC_SVG, self.side_px);
                }
                self.static_mark.as_ref()
            }
            BrandMotion::Intro(step) => {
                let idx = usize::from(step).min(INTRO_FRAMES - 1);
                if self.intro_frames[idx].is_none() {
                    let t = idx as f32 / (INTRO_FRAMES - 1) as f32;
                    let svg = INTRO_TEMPLATE.svg_at(t);
                    self.intro_frames[idx] = rasterize_svg(&svg, self.side_px);
                }
                self.intro_frames[idx].as_ref()
            }
            BrandMotion::Loading(frame_idx) => {
                let idx = frame_idx % LOADING_FRAMES;
                if self.loading_frames[idx].is_none() {
                    let t = idx as f32 / LOADING_FRAMES as f32;
                    let svg = LOADING_TEMPLATE.svg_at(t);
                    self.loading_frames[idx] = rasterize_svg(&svg, self.side_px);
                }
                self.loading_frames[idx].as_ref()
            }
        }
    }

    /// Computes the intro frame index from elapsed seconds (`None` once the 1.5s intro ends).
    pub fn intro_step(elapsed_secs: f32) -> Option<u16> {
        if elapsed_secs >= INTRO_DURATION_SECS {
            return None;
        }
        let ratio = (elapsed_secs / INTRO_DURATION_SECS).clamp(0.0, 1.0);
        Some((ratio * (INTRO_FRAMES - 1) as f32).round() as u16)
    }

    /// Computes the looping loading frame index from elapsed seconds.
    pub fn loading_step(elapsed_secs: f32) -> usize {
        let phase = (elapsed_secs % LOADING_DURATION_SECS) / LOADING_DURATION_SECS;
        ((phase * LOADING_FRAMES as f32) as usize) % LOADING_FRAMES
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn non_transparent_pixels(pm: &Pixmap) -> usize {
        pm.pixels().iter().filter(|p| p.alpha() > 0).count()
    }

    #[test]
    fn animation_timing_and_resize() {
        assert_eq!(BrandAnimator::intro_step(0.0), Some(0));
        assert_eq!(BrandAnimator::intro_step(INTRO_DURATION_SECS), None);
        assert_eq!(BrandAnimator::loading_step(LOADING_DURATION_SECS), 0);
        let mut anim = BrandAnimator::new(96);
        assert_eq!(anim.frame(BrandMotion::Static).expect("static").width(), 96);
        anim.set_size(64);
        assert_eq!(
            anim.frame(BrandMotion::Static).expect("resized").width(),
            64
        );
    }

    #[test]
    fn renders_verve_intro_loading_and_static_brand_keyframes() {
        let mut anim = BrandAnimator::new(96);

        let static_px = non_transparent_pixels(anim.frame(BrandMotion::Static).expect("static"));
        assert!(static_px > 4000, "static icon should cover squircle area");

        // Intro grows from tiny initial scale to full brand mark.
        let intro_start =
            non_transparent_pixels(anim.frame(BrandMotion::Intro(0)).expect("intro start"));
        let intro_mid =
            non_transparent_pixels(anim.frame(BrandMotion::Intro(24)).expect("intro mid"));
        let intro_end = non_transparent_pixels(
            anim.frame(BrandMotion::Intro((INTRO_FRAMES - 1) as u16))
                .expect("intro end"),
        );
        assert!(intro_start < intro_mid, "intro should expand from t=0");
        assert!(intro_end > 4000, "intro end should match full mark");

        // Loading frames should differ between rest and peak bounce.
        let load_0 = anim
            .frame(BrandMotion::Loading(0))
            .expect("load 0")
            .data()
            .to_vec();
        let load_15 = anim
            .frame(BrandMotion::Loading(15))
            .expect("load 15")
            .data()
            .to_vec();
        assert_ne!(load_0, load_15, "loading frames must animate");
    }
}
