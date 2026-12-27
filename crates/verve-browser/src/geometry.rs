//! 从绘制清单按需导出 DOM 几何，无需执行网页脚本。坐标单位是 CSS/窗口逻辑像素。
//! 只为有绘制项的元素建记录；不可见的 DOM、表单内容和任意 HTML 属性均不导出。
//! 文字与矩形命中遵循网页的绘制顺序，点击前用当前帧重查，禁止回放旧坐标。

use std::collections::HashMap;
use std::sync::Arc;

use serde::Serialize;
use verve_dom::{Dom, Node, NodeId, Rect, Snapshot};
use verve_layout::{Affine2D, Cursor, DisplayList, PaintItem, Placed};

mod targets;
use targets::Targets;

/// 同一帧的页面资源和宿主坐标。清单应包含用户已看到的预测滚动偏移。
/// 直接用它计算点击位置时，宿主应保证这一帧仍是当前画面。
#[derive(Clone)]
pub struct PresentedPage {
    pub list: Arc<DisplayList>,
    pub snapshot: Snapshot,
    pub viewport: [f32; 2],
    /// 左上、右上、右下、左下的圆角半径。
    pub viewport_corners: [f32; 4],
    pub window_origin: [f32; 2],
    /// 宿主弹层拦截指针时仍可检查几何，但不允许点击页面。
    pub blocked: bool,
}

/// 宿主按需读取正在显示的页面。导航后尚未收到新文档的完整帧时返回 None。
pub trait FrameSource {
    fn presented_page(&self) -> Option<PresentedPage>;
}

impl FrameSource for PresentedPage {
    fn presented_page(&self) -> Option<PresentedPage> {
        Some(self.clone())
    }
}

fn current_page(view: &dyn FrameSource) -> Option<PresentedPage> {
    view.presented_page()
        .filter(|page| page.viewport.iter().all(|&v| v.is_finite() && v > 0.))
}

#[cfg(feature = "gpui")]
impl FrameSource for verve_webview::DomView {
    fn presented_page(&self) -> Option<PresentedPage> {
        let handle = self.read_handle();
        Some(PresentedPage {
            list: self.capture_list()?,
            snapshot: handle.snapshot()?,
            viewport: self.viewport().into(),
            viewport_corners: self.viewport_corners(),
            window_origin: handle.window_origin(),
            blocked: handle.pointer_blocked(),
        })
    }
}

/// 在 UI 线程取得轻量只读句柄，随后可以在线程池构建几何或截图。
pub struct Frame {
    pub page: PresentedPage,
    tab_id: u64,
    generation: u64,
    scale: f32,
}

/// `(tab_id, generation, node)` 唯一标识当前文档中的节点。
/// revision 是渲染线程的清单版本，预测滚动可能在同一版本内改变画面。
#[derive(Debug, Serialize)]
pub struct Geometry {
    pub tab_id: u64,
    pub generation: u64,
    pub revision: u64,
    pub scale: f32,
    pub window_origin: [f32; 2],
    pub viewport: [f32; 2],
    /// 网页视口的圆角半径，顺序为左上、右上、右下、左下。
    pub viewport_corners: [f32; 4],
    pub scroll: [f32; 2],
    pub elements: Vec<Element>,
}

/// 矩形均为 [x, y, width, height]。visible 是裁剪后的视口包围盒，
/// 不做逐像素遮罩判断。click 仅在找到可命中点时给出，完全遮挡时为 null。
#[derive(Debug, Serialize)]
pub struct Element {
    pub node: NodeId,
    pub tag: String,
    pub role: Option<String>,
    pub label: Option<String>,
    pub interactive: bool,
    pub disabled: bool,
    pub viewport: [f32; 4],
    pub document: [f32; 4],
    pub window: [f32; 4],
    pub visible: Option<[f32; 4]>,
    pub click: Option<[f32; 2]>,
    pub window_click: Option<[f32; 2]>,
}

impl Frame {
    pub fn read(view: &dyn FrameSource, tab_id: u64, generation: u64, scale: f32) -> Option<Self> {
        Some(Self {
            page: current_page(view)?,
            tab_id,
            generation,
            scale,
        })
    }

    pub fn geometry(&self) -> Geometry {
        let page = &self.page;
        let scene = Scene::build(page, false);
        let scroll = page
            .list
            .root
            .and_then(|root| page.list.scrolls.get(&root))
            .copied()
            .unwrap_or_default();
        let elements = scene
            .boxes
            .iter()
            .map(|entry| {
                let node = entry.node;
                let dom = &page.snapshot.dom;
                let element = dom.get(node).expect("collected element");
                let disabled = disabled(dom, node);
                let click = scene.click(entry, disabled, None).map(|(_, at)| at);
                let label = ["aria-label", "alt", "title"]
                    .iter()
                    .filter_map(|attr| element.attr(attr))
                    .find(|value| !value.trim().is_empty())
                    .or(entry.text.as_deref())
                    .map(short);
                Element {
                    node,
                    tag: short(element.tag().expect("element tag")),
                    role: element.attr("role").map(short),
                    label,
                    interactive: entry.pointer || interactive(element),
                    disabled,
                    viewport: rect(entry.bounds, [0.; 2]),
                    document: rect(entry.bounds, scroll),
                    window: rect(entry.bounds, page.window_origin),
                    visible: entry.visible.map(|bounds| rect(bounds, [0.; 2])),
                    click,
                    window_click: click
                        .map(|[x, y]| [x + page.window_origin[0], y + page.window_origin[1]]),
                }
            })
            .collect();
        Geometry {
            tab_id: self.tab_id,
            generation: self.generation,
            revision: page.list.revision,
            scale: self.scale,
            window_origin: page.window_origin,
            viewport: page.viewport,
            viewport_corners: page.viewport_corners,
            scroll,
            elements,
        }
    }
}

/// 同步导出。长页面优先用 [Frame::read] 在后台处理。
pub fn capture(
    view: &dyn FrameSource,
    tab_id: u64,
    generation: u64,
    scale: f32,
) -> Option<Geometry> {
    Some(Frame::read(view, tab_id, generation, scale)?.geometry())
}

/// 返回实际的事件目标和视口坐标。调用者先核对 tab_id、generation，
/// 再将返回的目标传给 Pointer，保留行内链接和嵌套元素的正常事件冒泡。
pub fn click_point(view: &dyn FrameSource, node: NodeId) -> Option<(NodeId, [f32; 2])> {
    Scene::build(&current_page(view)?, true).point(node, None)
}

/// 校验指定的窗口逻辑像素位置仍落在目标元素上，拒绝越界、遮挡和失效节点。
pub fn click_at(
    view: &dyn FrameSource,
    node: NodeId,
    window_point: [f32; 2],
) -> Option<(NodeId, [f32; 2])> {
    let page = current_page(view)?;
    let [x, y] = window_point;
    let [left, top] = page.window_origin;
    Scene::build(&page, true).point(node, Some([x - left, y - top]))
}

fn rect(bounds: Rect, [dx, dy]: [f32; 2]) -> [f32; 4] {
    [bounds.x + dx, bounds.y + dy, bounds.width, bounds.height]
}

fn short(text: &str) -> String {
    text.trim().chars().take(96).collect()
}

fn interactive(element: &Node) -> bool {
    matches!(
        element.tag(),
        Some("button" | "input" | "textarea" | "select" | "summary" | "label")
    ) || (element.tag() == Some("a") && element.attr("href").is_some())
        || matches!(
            element.attr("role"),
            Some(
                "button"
                    | "link"
                    | "checkbox"
                    | "radio"
                    | "switch"
                    | "tab"
                    | "textbox"
                    | "menuitem"
                    | "option"
                    | "combobox"
                    | "slider"
            )
        )
        || element.attr("onclick").is_some()
        || element.attr("tabindex").is_some()
        || element
            .attr("contenteditable")
            .is_some_and(|value| !value.eq_ignore_ascii_case("false"))
}

fn action_owner(dom: &Dom, node: NodeId) -> Option<NodeId> {
    std::iter::successors(Some(node), |&id| dom.parent_element(id))
        .find(|&id| dom.get(id).is_some_and(interactive))
}

pub(crate) fn disabled(dom: &Dom, node: NodeId) -> bool {
    std::iter::successors(Some(node), |&n| dom.parent(n)).any(|id| {
        dom.get(id).is_some_and(|element| {
            element.attr("inert").is_some()
                || element
                    .attr("aria-disabled")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true"))
                || (matches!(
                    element.tag(),
                    Some("button" | "input" | "textarea" | "select" | "option")
                ) && dom.is_disabled(id))
        })
    })
}

/// 只在导出几何时提取标签，跳过可编辑内容与表单控件的文字。
fn export_label<'a>(
    dom: &Dom,
    node: NodeId,
    element: &'a Node,
    text: bool,
    within: bool,
) -> Option<&'a str> {
    if within || dom.is_editable(node) {
        return None;
    }
    let label = if text
        && element.is_text()
        && !matches!(
            dom.get(node).and_then(Node::tag),
            Some("input" | "textarea" | "select" | "option")
        ) {
        element.data()
    } else {
        element.attr("alt")
    };
    label.filter(|value| !value.trim().is_empty())
}

#[derive(Default)]
struct Entry {
    node: NodeId,
    bounds: Rect,
    visible: Option<Rect>,
    text: Option<String>,
    pointer: bool,
    // 元素有边框盒时优先使用它，行内链接等无独立盒的元素才取文字片段并集。
    primary: bool,
}

struct Scene<'a> {
    frame: &'a PresentedPage,
    boxes: Vec<Entry>,
    by_node: HashMap<NodeId, usize>,
    targets: Targets,
}

impl<'a> Scene<'a> {
    fn build(frame: &'a PresentedPage, within: bool) -> Self {
        let [w, h] = frame.viewport;
        let port = Rect::new(0., 0., w, h);
        let items = if within {
            frame.list.placed_within(&|_| None, port)
        } else {
            frame.list.placed(&|_| None)
        };
        let mut scene = Self {
            frame,
            boxes: Vec::new(),
            by_node: HashMap::new(),
            targets: Targets::new(port, frame.viewport_corners),
        };
        for (at, item) in items.iter().enumerate() {
            let Some((raw, bounds)) = source(&items, at) else {
                continue;
            };
            let snapshot = &frame.snapshot;
            let dom = &snapshot.dom;
            let owner = snapshot.pseudo_source(raw).map_or(raw, |(node, _)| node);
            let Some(element) = dom.get(owner) else {
                continue;
            };
            let text = matches!(item.item, PaintItem::Glyphs { .. });
            let node = if element.is_element() {
                owner
            } else if let Some(parent) = dom.parent_element(owner) {
                parent
            } else {
                continue;
            };
            let transform = item.transform.map(|m| Affine2D { m }).unwrap_or_default();
            let placed = transform.map_rect(bounds);
            if !valid(placed) {
                continue;
            }
            let clipped = item
                .clip
                .map_or(Some(bounds), |clip| clip.intersection(&bounds))
                .filter(|&r| valid(r));
            let visible = clipped
                .and_then(|r| transform.map_rect(r).intersection(&port))
                .filter(|&r| valid(r) && scene.targets.intersects_viewport(r));
            let hit = matches!(item.item, PaintItem::Hitbox { .. });
            let pointer = matches!(
                item.item,
                PaintItem::Hitbox {
                    cursor: Cursor::Pointer,
                    ..
                }
            );
            let shown = item.opacity > 0.;
            if let (Some(local), Some(area)) = (clipped, visible)
                && (hit
                    || (text
                        && snapshot.style(node, "pointer-events").map(str::trim) != Some("none")))
            {
                scene.targets.add(node, local, area, transform, text, shown);
            }
            let visible = visible.filter(|_| shown);
            let primary = hit || matches!(item.item, PaintItem::Box(_));
            let entry = scene.record(node, placed, visible, primary);
            entry.pointer |= pointer;
            if shown && (text || hit || matches!(item.item, PaintItem::Image { .. })) {
                let label = export_label(dom, node, element, text, within);
                if let Some(value) = label {
                    entry.text.get_or_insert_with(|| short(value));
                }
                // 纯行内的链接可能只有内部 span 的字形或图片，保留对应的操作对象。
                if let Some(parent) = action_owner(dom, node).filter(|&id| id != node) {
                    let parent = scene.record(parent, placed, visible, false);
                    if let Some(value) = label {
                        parent.text.get_or_insert_with(|| short(value));
                    }
                }
            }
        }
        scene
    }

    fn record(
        &mut self,
        node: NodeId,
        bounds: Rect,
        visible: Option<Rect>,
        primary: bool,
    ) -> &mut Entry {
        let idx = self.by_node.entry(node).or_insert_with(|| {
            self.boxes.push(Entry {
                node,
                bounds,
                visible,
                primary,
                ..Entry::default()
            });
            self.boxes.len() - 1
        });
        let entry = &mut self.boxes[*idx];
        if primary && !entry.primary {
            entry.primary = true;
            entry.bounds = bounds;
            entry.visible = visible;
        } else if primary == entry.primary {
            entry.bounds = entry.bounds.union(&bounds);
            if let Some(area) = visible {
                entry.visible = Some(entry.visible.map_or(area, |prev| prev.union(&area)));
            }
        }
        entry
    }

    fn point(&self, node: NodeId, at: Option<[f32; 2]>) -> Option<(NodeId, [f32; 2])> {
        let entry = &self.boxes[*self.by_node.get(&node)?];
        self.click(entry, disabled(&self.frame.snapshot.dom, node), at)
    }

    fn click(
        &self,
        entry: &Entry,
        disabled: bool,
        at: Option<[f32; 2]>,
    ) -> Option<(NodeId, [f32; 2])> {
        if self.frame.blocked || disabled {
            return None;
        }
        self.targets
            .point(&self.frame.snapshot.dom, entry.node, entry.visible?, at)
    }
}

fn valid(r: Rect) -> bool {
    r.width > 0. && r.height > 0. && rect(r, [0.; 2]).iter().all(|v| v.is_finite())
}

/// 复用引擎解析后的滚动、粘性定位、裁剪和文字宽高，不再解析 CSS。
pub(crate) fn source(items: &[Placed<'_>], at: usize) -> Option<(NodeId, Rect)> {
    let placed = items.get(at)?;
    let (id, rect) = match placed.item {
        PaintItem::Box(item) => (item.node, item.bounds),
        PaintItem::Control(item) => (item.node, item.bounds),
        PaintItem::BorderImage(item) => (item.node, item.bounds),
        PaintItem::Image { node, clip, .. } | PaintItem::Video { node, clip, .. } => (*node, *clip),
        PaintItem::Hitbox { node, bounds, .. } => (*node, *bounds),
        PaintItem::Scroller { node, viewport, .. } => (*node, *viewport),
        PaintItem::Glyphs { node, .. } => {
            return Some((*node, verve_webview::plan::text_target(items, at)?));
        }
        _ => return None,
    };
    Some((id, placed.in_window(rect)))
}

#[cfg(test)]
mod tests;
