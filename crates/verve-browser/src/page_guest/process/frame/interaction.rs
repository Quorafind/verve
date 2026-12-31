//! 宿主上的光标、链接提示与下拉菜单。网页事件仍交给子进程的真实布局命中。

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use verve_dom::{NodeId, Rect, Snapshot};
use verve_layout::{
    ControlItem, ControlKind, ControlLook, Cursor, DisplayList, Fill, ObjectFit, PaintItem,
    ResolvedHitbox, SelectOption,
};

use verve_webview::plan::{Command, Shape, TextBox, commands_bounds, paint_steps};

use super::{grown, invalid};

const MAX_HITS: usize = 65_536;
const MAX_SCROLLERS: usize = 1024;
const MAX_OVERLAYS: usize = 64;
const MAX_OPTIONS: usize = 16_384;
const MAX_LABEL_BYTES: usize = 2 << 20;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Hits(
    #[serde(deserialize_with = "verve_dom::bounded_vec::<_, _, MAX_HITS>")] pub Vec<Hit>,
);

// wire 上仅接受显式列出的光标，不把对端传来的数值直接转成 Rust 枚举。
#[derive(Serialize, Deserialize)]
#[serde(remote = "Cursor")]
enum WireCursor {
    Auto,
    Default,
    None,
    ContextMenu,
    Help,
    Pointer,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Text,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    Grab,
    Grabbing,
    AllScroll,
    ColResize,
    RowResize,
    NResize,
    EResize,
    SResize,
    WResize,
    NeResize,
    NwResize,
    SeResize,
    SwResize,
    EwResize,
    NsResize,
    NeswResize,
    NwseResize,
    ZoomIn,
    ZoomOut,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(super) struct Hit {
    pub node: NodeId,
    bounds: Rect,
    #[serde(with = "WireCursor")]
    cursor: Cursor,
}

pub(super) fn finite(rect: Rect) -> bool {
    [
        rect.x,
        rect.y,
        rect.width,
        rect.height,
        rect.x + rect.width,
        rect.y + rect.height,
    ]
    .into_iter()
    .all(f32::is_finite)
        && rect.width >= 0.
        && rect.height >= 0.
}

impl Hit {
    pub fn capture(
        found: &[ResolvedHitbox],
        texts: &[TextBox],
        snapshot: Option<&Snapshot>,
        window: Rect,
        previous: Option<&[Self]>,
    ) -> Option<Vec<Self>> {
        // 极端重叠页面只保留绘制顺序最靠上的提示框，不能改变实际点中的节点。
        let mut boxes = found.iter().rev();
        let mut runs = texts.iter().rev().peekable();
        let visible = std::iter::from_fn(move || {
            loop {
                let (node, bounds, cursor) =
                    if let Some(text) = runs.next_if(|text| text.after >= boxes.len()) {
                        let Some((node, cursor)) = snapshot.and_then(|snapshot| {
                            verve_webview::cursor::text_hit(snapshot, text.node)
                        }) else {
                            continue;
                        };
                        (node, text.bounds, cursor)
                    } else {
                        let hit = boxes.next()?;
                        (hit.node, hit.bounds, hit.cursor)
                    };
                if let Some(bounds) = bounds.intersection(&window)
                    && finite(bounds)
                    && bounds.width > 0.
                    && bounds.height > 0.
                {
                    return Some(Self {
                        node,
                        bounds,
                        cursor,
                    });
                }
            }
        })
        .take(MAX_HITS);
        // 先按宿主实际接收的顺序反向比较，纯动画帧免去分配、搬移和反转。
        // 克隆的只是借用切片的迭代器，命中区域改变时才构造新表。
        if previous.is_some_and(|old| visible.clone().eq(old.iter().rev().copied())) {
            return None;
        }
        let mut hits: Vec<_> = visible.collect();
        hits.reverse();
        Some(hits)
    }

    pub fn validate(hits: &[Self]) -> io::Result<()> {
        if hits.len() > MAX_HITS || hits.iter().any(|hit| !finite(hit.bounds)) {
            return Err(invalid("invalid renderer hitboxes"));
        }
        Ok(())
    }

    pub fn item(&self, zoom: f32) -> PaintItem {
        PaintItem::Hitbox {
            node: self.node,
            bounds: grown(self.bounds, zoom),
            cursor: self.cursor,
            app_region: None,
        }
    }
}

#[derive(PartialEq, Serialize, Deserialize)]
struct Choice {
    label: String,
    selected: bool,
    disabled: bool,
    group: Option<String>,
}

#[derive(PartialEq, Serialize, Deserialize)]
pub(super) struct Select {
    node: NodeId,
    bounds: Rect,
    #[serde(deserialize_with = "verve_dom::bounded_vec::<_, _, MAX_OPTIONS>")]
    choices: Vec<Choice>,
}

impl Select {
    pub fn capture(list: &DisplayList, snapshot: &Snapshot) -> Option<Self> {
        let node = snapshot.dom.focused?;
        if snapshot.dom.get(node)?.tag() != Some("select") {
            return None;
        }
        let (bounds, options) = verve_webview::popup::find(list, node, &|_| None)?;
        if !finite(bounds) || options.len() > MAX_OPTIONS {
            return None;
        }
        let mut budget = MAX_LABEL_BYTES;
        let mut choices = Vec::with_capacity(options.len());
        for option in options.iter() {
            budget = budget
                .checked_sub(option.label.len() + option.group.as_ref().map_or(0, String::len))?;
            choices.push(Choice {
                label: option.label.clone(),
                selected: option.selected,
                disabled: option.disabled,
                group: option.group.clone(),
            });
        }
        Some(Self {
            node,
            bounds,
            choices,
        })
    }

    pub fn into_item(self, zoom: f32) -> io::Result<PaintItem> {
        if !finite(self.bounds)
            || self.choices.len() > MAX_OPTIONS
            || self
                .choices
                .iter()
                .map(|c| c.label.len() + c.group.as_ref().map_or(0, String::len))
                .sum::<usize>()
                > MAX_LABEL_BYTES
        {
            return Err(invalid("invalid renderer select"));
        }
        // Popup 按可见序号提交选择。表单值保留在子进程，投影只提供锚点和标签。
        let options: Arc<[SelectOption]> = self
            .choices
            .into_iter()
            .map(|c| SelectOption {
                label: c.label,
                selected: c.selected,
                disabled: c.disabled,
                group: c.group,
                value: String::new(),
            })
            .collect();
        Ok(PaintItem::Control(Box::new(ControlItem {
            node: self.node,
            bounds: grown(self.bounds, zoom),
            kind: ControlKind::Select {
                options,
                multiple: false,
                list: None,
            },
            look: ControlLook {
                accent: [0.; 4],
                color: [0.; 4],
                caret: [0.; 4],
                disabled: false,
                dark: false,
            },
        })))
    }
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(super) struct ProjectedScroller {
    pub node: NodeId,
    pub viewport: Rect,
    pub clip: Option<Rect>,
    pub content: [f32; 2],
    pub offset: [f32; 2],
    pub back: [bool; 2],
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Scrollers {
    pub root: Option<NodeId>,
    pub predict_root: bool,
    #[serde(deserialize_with = "verve_dom::bounded_vec::<_, _, MAX_SCROLLERS>")]
    pub items: Vec<ProjectedScroller>,
}

impl Scrollers {
    pub fn capture(list: &DisplayList, window: Rect, previous: Option<&Self>) -> Option<Self> {
        let mut items = Vec::new();
        for scroller in list.resolved_scrollers(&|_| None) {
            if items.len() >= MAX_SCROLLERS {
                break;
            }
            if !finite(scroller.viewport)
                || !scroller
                    .content
                    .into_iter()
                    .all(|v| v.is_finite() && v >= 0.)
                || !scroller.offset.into_iter().all(f32::is_finite)
            {
                continue;
            }
            let clipped = scroller
                .clip
                .and_then(|clip| clip.intersection(&scroller.viewport))
                .unwrap_or(scroller.viewport);
            let visible = clipped.intersection(&window);
            if visible.is_none() && Some(scroller.node) != list.root {
                continue;
            }
            let clip = scroller
                .clip
                .and_then(|clip| clip.intersection(&window))
                .filter(|clip| finite(*clip) && *clip != scroller.viewport);
            items.push(ProjectedScroller {
                node: scroller.node,
                viewport: scroller.viewport,
                clip,
                content: scroller.content,
                offset: scroller.offset,
                back: [scroller.least[0] < 0., scroller.least[1] < 0.],
            });
        }
        let predict_root = list
            .root
            .is_some_and(|root| root_scroll_predictable(list, root, window, &items));
        let next = Self {
            root: list.root,
            predict_root,
            items,
        };
        (previous != Some(&next)).then_some(next)
    }

    pub fn validate(&self) -> io::Result<()> {
        if self.items.len() > MAX_SCROLLERS || (self.predict_root && self.root.is_none()) {
            return Err(invalid("invalid renderer scrollers"));
        }
        for s in &self.items {
            if !finite(s.viewport)
                || s.clip.is_some_and(|clip| !finite(clip))
                || !s.content.into_iter().all(|v| v.is_finite() && v >= 0.)
                || !s.offset.into_iter().all(f32::is_finite)
            {
                return Err(invalid("invalid renderer scroller geometry"));
            }
        }
        Ok(())
    }

    pub fn build(&self, factor: f32) -> (Vec<PaintItem>, HashMap<NodeId, [f32; 2]>, Vec<NodeId>) {
        let mut items = Vec::with_capacity(self.items.len());
        let mut scrolls = HashMap::with_capacity(self.items.len());
        let mut sticky_scrolls = Vec::new();
        for s in &self.items {
            let offset = [s.offset[0] * factor, s.offset[1] * factor];
            scrolls.insert(s.node, offset);
            if !(self.predict_root && Some(s.node) == self.root) {
                sticky_scrolls.push(s.node);
            }
            if let Some(clip) = s.clip {
                items.push(PaintItem::PushClip {
                    bounds: grown(clip, factor),
                    radii: [0.; 4],
                });
            }
            items.push(PaintItem::Scroller {
                node: s.node,
                viewport: grown(s.viewport, factor),
                content: [s.content[0] * factor, s.content[1] * factor],
                back: s.back,
                scrollbar: false,
                scrollbar_style: None,
            });
            if s.clip.is_some() {
                items.push(PaintItem::PopClip);
            }
        }
        (items, scrolls, sticky_scrolls)
    }
}

/// Returns `true` only when shifting the entire projected viewport tile grid on a `root` wheel
/// scroll will not detach `position: fixed`, `position: sticky`, or `background-attachment: fixed`
/// content baked into the rasterized tiles.
fn root_scroll_predictable(
    list: &DisplayList,
    root: NodeId,
    window: Rect,
    scrollers: &[ProjectedScroller],
) -> bool {
    if list.sticky_scrolls.contains(&root) {
        return false;
    }
    let Some(root_scroller) = scrollers.iter().find(|s| s.node == root) else {
        return false;
    };
    let can_scroll = root_scroller.content[0] > root_scroller.viewport.width + 0.5
        || root_scroller.content[1] > root_scroller.viewport.height + 0.5;
    if !can_scroll {
        return false;
    }
    let mut scroll_stack: Vec<bool> = Vec::new();
    let mut root_depth = 0usize;
    for (index, item) in list.items.iter().enumerate() {
        match item {
            PaintItem::PushScroll { node } => {
                let is_root = *node == root;
                scroll_stack.push(is_root);
                if is_root {
                    root_depth += 1;
                }
            }
            PaintItem::PopScroll => {
                if scroll_stack.pop() == Some(true) {
                    root_depth = root_depth.saturating_sub(1);
                }
            }
            PaintItem::PushSticky(spec) if spec.scroller == root => return false,
            PaintItem::Box(b) => {
                if b.extras.as_deref().is_some_and(|ex| {
                    ex.background
                        .iter()
                        .any(|fill| matches!(fill, Fill::Picture { fixed: true, .. }))
                }) {
                    return false;
                }
                if root_depth == 0 {
                    let is_solid_canvas = index == 0
                        && b.extras.is_none()
                        && b.radii == [0.; 4]
                        && b.bounds.x <= 0.5
                        && b.bounds.y <= 0.5
                        && b.bounds.x + b.bounds.width >= window.width - 0.5
                        && b.bounds.y + b.bounds.height >= window.height - 0.5;
                    if !is_solid_canvas && b.bounds.intersection(&window).is_some() {
                        return false;
                    }
                }
            }
            PaintItem::Glyphs { .. }
            | PaintItem::Image { .. }
            | PaintItem::Video { .. }
            | PaintItem::Control(_)
            | PaintItem::BorderImage(_)
            | PaintItem::Decoration { .. }
            | PaintItem::BackdropFilter { .. }
                if root_depth == 0 =>
            {
                return false;
            }
            _ => {}
        }
    }
    true
}

/// 跨进程直通视频、WebGL/WebGPU 共享 GPU 表面或跨进程 OOPIF 在宿主投影清单中的几何描述。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProjectedOverlay {
    pub node: NodeId,
    pub bounds: Rect,
    pub visible: Rect,
    pub clip: Option<Rect>,
    pub radii: [f32; 4],
    pub alpha: f32,
    pub underlay: bool,
}

impl ProjectedOverlay {
    fn shown(&self, window: Rect) -> Option<Rect> {
        let Self {
            bounds,
            visible,
            radii,
            alpha,
            ..
        } = *self;
        if !finite(bounds)
            || !finite(visible)
            || !alpha.is_finite()
            || alpha <= 0.
            || !radii.into_iter().all(|r| r.is_finite() && r >= 0.)
        {
            return None;
        }
        let effective_clip = match self.clip {
            Some(c) if finite(c) => visible.intersection(&c),
            Some(_) => None,
            None => Some(visible),
        };

        let shown = effective_clip?.intersection(&window)?;
        if shown.width <= 0. || shown.height <= 0. {
            return None;
        }
        Some(shown)
    }
    pub(crate) fn scaled(self, factor: f32) -> Self {
        Self {
            node: self.node,
            bounds: grown(self.bounds, factor),
            visible: grown(self.visible, factor),
            clip: self.clip.map(|c| grown(c, factor)),
            radii: self.radii.map(|r| r * factor),
            alpha: self.alpha,
            underlay: self.underlay,
        }
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Overlays(
    #[serde(deserialize_with = "verve_dom::bounded_vec::<_, _, MAX_OVERLAYS>")]
    pub  Vec<ProjectedOverlay>,
);

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct RemoteFrames(
    #[serde(deserialize_with = "verve_dom::bounded_vec::<_, _, MAX_OVERLAYS>")]
    pub  Vec<ProjectedOverlay>,
);

pub(super) struct ExtractedSlots {
    pub overlays: Option<Overlays>,
    pub remote_frames: Option<RemoteFrames>,
    pub underlay_holes: HashSet<NodeId>,
}

fn slot_command(group: &[Command]) -> Option<(&Command, std::ops::Range<usize>)> {
    Some(match group {
        [cmd] => (cmd, 0..1),
        [
            Command {
                shape: Shape::RoundedClipBegin { .. },
                clip: None,
            },
            cmd,
            Command {
                shape: Shape::RoundedClipEnd,
                ..
            },
        ] => (cmd, 0..3),
        [
            Command {
                shape: Shape::OpacityBegin(_),
                clip: None,
            },
            _,
            cmd,
            Command {
                shape: Shape::OpacityEnd,
                ..
            },
        ] => (cmd, 2..3),
        _ => return None,
    })
}

/// 只拆能完整表示为单个槽位的效果组。圆角不能被二次裁切，透明度组里的
/// 边框必须完全在内容之外，否则单独混合子帧会改变背景或其它元素的颜色。
fn projected_slot(group: &[Command]) -> Option<(ProjectedOverlay, std::ops::Range<usize>)> {
    let (cmd, remove) = slot_command(group)?;
    let Shape::Video {
        bounds,
        mut visible,
        mut radii,
        node,
        mut alpha,
    } = cmd.shape
    else {
        return None;
    };
    match group[0].shape {
        Shape::RoundedClipBegin {
            bounds: outer,
            radii: corners,
        } => {
            if bounds == outer {
                radii = std::array::from_fn(|i| radii[i].max(corners[i]));
            } else if radii == [0.; 4]
                && bounds.intersection(&outer) == Some(outer)
                && visible.intersection(&outer) == Some(outer)
            {
                // object-fit: cover 或父元素 overflow:hidden。保留完整采样坐标，只裁可见区。
                visible = outer;
                radii = corners;
            } else {
                return None;
            }
        }
        Shape::OpacityBegin(opacity) => {
            let (outer, widths, corners) = match group[1].shape {
                Shape::Border {
                    bounds,
                    widths,
                    radii,
                    ..
                }
                | Shape::StyledBorder {
                    bounds,
                    widths,
                    radii,
                    ..
                } => (bounds, widths, radii),
                _ => return None,
            };
            let [top, right, bottom, left] = widths;
            if corners != [0.; 4]
                || bounds.x < outer.x + left
                || bounds.y < outer.y + top
                || bounds.x + bounds.width > outer.x + outer.width - right
                || bounds.y + bounds.height > outer.y + outer.height - bottom
            {
                return None;
            }
            alpha *= opacity;
        }
        _ => {}
    }
    Some((
        ProjectedOverlay {
            node,
            bounds,
            visible,
            radii,
            alpha,
            clip: cmd.clip,
            underlay: false,
        },
        remove,
    ))
}

fn apply_slot_edits(
    commands: &mut Vec<Command>,
    flattened: Vec<(usize, Command)>,
    remove_indices: Vec<usize>,
) {
    for (index, cmd) in flattened {
        commands[index] = cmd;
    }
    if !remove_indices.is_empty() {
        let mut drop_iter = remove_indices.into_iter().peekable();
        let mut idx = 0usize;
        commands.retain(|_| {
            let keep = drop_iter.next_if_eq(&idx).is_none();
            idx += 1;
            keep
        });
    }
}

impl Overlays {
    /// 从可见绘制命令中识别归属 `direct_nodes`（直通视频/GPU 画布）与 `remote_frame_nodes`
    /// （跨进程 OOPIF `<iframe>`）的顶层 `Shape::Video`：
    /// - 无后续内容遮挡时直接从 `commands` 中移除（overlay），图块光栅完全跳过该节点；
    /// - 有后续 HTML 控件/字幕/浮层遮挡时保留该命令并加入 `underlay_holes`（underlay），由光栅器在该区域挖出透明孔。
    pub fn extract(
        commands: &mut Vec<Command>,
        direct_nodes: &HashSet<NodeId>,
        remote_frame_nodes: &HashSet<NodeId>,
        window: Rect,
        prev_overlays: Option<&Self>,
        prev_frames: Option<&RemoteFrames>,
    ) -> ExtractedSlots {
        if direct_nodes.is_empty() && remote_frame_nodes.is_empty() {
            let empty_ov = Self::default();
            let empty_rf = RemoteFrames::default();
            return ExtractedSlots {
                overlays: (prev_overlays != Some(&empty_ov)).then_some(empty_ov),
                remote_frames: (prev_frames != Some(&empty_rf)).then_some(empty_rf),
                underlay_holes: HashSet::new(),
            };
        }
        let mut overlays = Vec::new();
        let mut frames = Vec::new();
        let mut underlay_holes = HashSet::new();
        let mut remove_indices = Vec::new();
        let mut flattened = Vec::new();
        for step in paint_steps(commands) {
            let Some((mut entry, remove)) = projected_slot(step.commands) else {
                continue;
            };
            let node = entry.node;
            let is_direct = direct_nodes.contains(&node);
            let is_frame = !is_direct && remote_frame_nodes.contains(&node);
            if (!is_direct && !is_frame)
                || (is_direct && overlays.len() >= MAX_OVERLAYS)
                || (is_frame && frames.len() >= MAX_OVERLAYS)
            {
                continue;
            }
            let Some(shown) = entry.shown(window) else {
                continue;
            };
            let step_end = step.prior.len() + step.commands.len();
            let (occluded, needs_backdrop) = check_occluders(&commands[step_end..], shown);
            if is_direct && (needs_backdrop || (occluded && entry.alpha < 0.999)) {
                continue;
            }
            if occluded {
                underlay_holes.insert(node);
                // 圆角组在独立的临时图层上绘制。在那里清空像素无法挖穿父图层，
                // 还会再次读取视频。把已验证的单表面圆角组展开到原绘制顺序。
                if matches!(step.commands[0].shape, Shape::RoundedClipBegin { .. }) {
                    let first = step.prior.len();
                    flattened.push((
                        first,
                        Command {
                            shape: Shape::Video {
                                node,
                                bounds: entry.bounds,
                                visible: entry.visible,
                                radii: entry.radii,
                                alpha: entry.alpha,
                            },
                            clip: entry.clip,
                        },
                    ));
                    remove_indices.extend(first + 1..step_end);
                }
            } else {
                remove_indices.extend(remove.map(|i| step.prior.len() + i));
            }
            entry.alpha = entry.alpha.clamp(0., 1.);
            entry.underlay = occluded;
            if is_direct {
                overlays.push(entry);
            } else {
                frames.push(entry);
            }
        }
        apply_slot_edits(commands, flattened, remove_indices);
        let next_ov = Self(overlays);
        let next_rf = RemoteFrames(frames);
        ExtractedSlots {
            overlays: (prev_overlays != Some(&next_ov)).then_some(next_ov),
            remote_frames: (prev_frames != Some(&next_rf)).then_some(next_rf),
            underlay_holes,
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        validate_overlays(&self.0, "too many renderer overlays")
    }

    pub fn append(&self, items: &mut Vec<PaintItem>, factor: f32, underlay: bool) {
        for o in &self.0 {
            if o.underlay != underlay {
                continue;
            }
            let clip = o
                .clip
                .and_then(|c| o.visible.intersection(&c))
                .unwrap_or(o.visible);
            let has_clip = o.radii.into_iter().any(|r| r > 0.);
            let has_opacity = o.alpha < 0.999;
            if has_opacity {
                items.push(PaintItem::PushOpacity {
                    node: o.node,
                    opacity: o.alpha,
                });
            }
            if has_clip {
                items.push(PaintItem::PushClip {
                    bounds: grown(clip, factor),
                    radii: o.radii.map(|r| r * factor),
                });
            }
            items.push(PaintItem::Video {
                node: o.node,
                bounds: grown(o.bounds, factor),
                clip: grown(clip, factor),
                fit: ObjectFit::Fill,
            });
            if has_clip {
                items.push(PaintItem::PopClip);
            }
            if has_opacity {
                items.push(PaintItem::PopOpacity);
            }
        }
    }
}

impl RemoteFrames {
    pub fn validate(&self) -> io::Result<()> {
        validate_overlays(&self.0, "too many renderer remote frames")
    }

    pub fn scaled(&self, factor: f32) -> Arc<[ProjectedOverlay]> {
        self.0.iter().map(|o| o.scaled(factor)).collect()
    }
}

fn validate_overlays(items: &[ProjectedOverlay], count_err: &'static str) -> io::Result<()> {
    if items.len() > MAX_OVERLAYS {
        return Err(invalid(count_err));
    }
    for o in items {
        if !finite(o.bounds)
            || !finite(o.visible)
            || o.clip.is_some_and(|c| !finite(c))
            || !o.radii.into_iter().all(|r| r.is_finite() && r >= 0.)
            || !o.alpha.is_finite()
            || !(0.0..=1.0).contains(&o.alpha)
        {
            return Err(invalid("invalid renderer overlay geometry"));
        }
    }
    Ok(())
}

fn check_occluders(after: &[Command], shown: Rect) -> (bool, bool) {
    let mut occluded = false;
    for step in paint_steps(after) {
        if commands_bounds(step.commands).is_none_or(|b| b.intersection(&shown).is_none()) {
            continue;
        }
        if step
            .commands
            .iter()
            .any(|c| matches!(c.shape, Shape::BackdropFilter { .. } | Shape::BlendBegin(_)))
        {
            return (true, true);
        }
        occluded = true;
    }
    (occluded, false)
}
