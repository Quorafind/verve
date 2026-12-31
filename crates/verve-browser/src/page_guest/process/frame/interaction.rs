//! 宿主上的光标、链接提示与下拉菜单。网页事件仍交给子进程的真实布局命中。

use std::io;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use verve_dom::{NodeId, Rect, Snapshot};
use verve_layout::{
    ControlItem, ControlKind, ControlLook, Cursor, DisplayList, PaintItem, ResolvedHitbox,
    SelectOption,
};

use verve_webview::plan::TextBox;

use super::{grown, invalid};

const MAX_HITS: usize = 65_536;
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
