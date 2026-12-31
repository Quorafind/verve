//! 跨进程仅传宿主用于命中、悬停、复制粘贴及输入法的可见片段。
//! 页面仍在渲染进程做布局、确定事件目标和执行脚本，不能在此树上重新求解布局。

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::ops::Range;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, de};

use super::{Dom, MAX_GENERATION, Node, NodeId, NodeKind, Slot, atoms, split};
use crate::css::takes_dark;
use crate::{Computed, Draft, Snapshot, SnapshotData, Style, utf8_offset_to_utf16};

const MAX_NODES: usize = 4096;
const MAX_DEPTH: usize = 128;
const MAX_CONTENT: usize = 1024 * 1024;
const MAX_FIELD: usize = 256 * 1024;
const MAX_URL: usize = 16 * 1024;
const MAX_TAG: usize = 128;

// 固定属性名，避免将事件处理代码、任意 data-*、value、内联样式传入宿主。
const ATTRS: &[&str] = &[
    "type",
    "readonly",
    "disabled",
    "contenteditable",
    "inert",
    "hidden",
    "aria-disabled",
    "tabindex",
    "href",
    "id",
    "role",
    "aria-label",
    "title",
    "alt",
];

/// 可跨进程提交给宿主的交互信息。不包含脚本、媒体、完整 DOM 或样式表。
#[derive(Clone, Serialize, Deserialize)]
pub struct HostSnapshot {
    revision: u64,
    viewport: (f32, f32),
    dpr: f32,
    url: String,
    base: Option<String>,
    roots: [NodeId; 3],
    /// 根元素声明支持的配色，决定宿主在网页下方铺什么底色。
    #[serde(default)]
    scheme: Scheme,
    focused: Option<NodeId>,
    field: Option<Field>,
    #[serde(deserialize_with = "bounded_vec::<_, _, MAX_NODES>")]
    nodes: Vec<HostNode>,
}

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
enum Scheme {
    #[default]
    Light,
    Dark,
    Either,
}

impl Scheme {
    fn capture(snapshot: &Snapshot) -> Self {
        let Some(scheme) = snapshot.style(snapshot.dom.html, "color-scheme") else {
            return Self::Light;
        };
        match (takes_dark(scheme, true), takes_dark(scheme, false)) {
            (true, true) => Self::Dark,
            (true, false) => Self::Either,
            _ => Self::Light,
        }
    }

    fn style(self) -> Option<&'static str> {
        match self {
            Self::Light => None,
            Self::Dark => Some("dark"),
            Self::Either => Some("light dark"),
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct HostNode {
    id: NodeId,
    parent: Option<NodeId>,
    kind: Kind,
    no_select: bool,
    no_pointer: bool,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
enum Kind {
    Document,
    Element {
        tag: String,
        #[serde(deserialize_with = "bounded_vec::<_, _, { ATTRS.len() }>")]
        attrs: Vec<(u8, String)>,
    },
    Text(String),
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Field {
    text: String,
    selection: Range<usize>,
    reversed: bool,
    marked: Option<Range<usize>>,
}

fn invalid() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        "invalid renderer interaction snapshot",
    )
}

/// 跨进程序列在反序列化时就限长，避免极短的伪造序列元素展开成巨型 Vec。
pub fn bounded_vec<'de, D, T, const MAX: usize>(decoder: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Bounded<T, const N: usize>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const N: usize> de::Visitor<'de> for Bounded<T, N> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "at most {N} entries")
        }
        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let len = seq.size_hint().unwrap_or(0);
            if len > N {
                return Err(de::Error::invalid_length(len, &self));
            }
            let mut items = Vec::with_capacity(len);
            while let Some(value) = seq.next_element()? {
                if items.len() == N {
                    return Err(de::Error::invalid_length(N + 1, &self));
                }
                items.push(value);
            }
            Ok(items)
        }
    }
    decoder.deserialize_seq(Bounded::<T, MAX>(std::marker::PhantomData))
}

fn address(url: &str) -> String {
    if url.starts_with("data:") {
        "data:,".into()
    } else if url.len() > MAX_URL {
        String::new()
    } else {
        url.into()
    }
}

impl HostSnapshot {
    /// 只允许版本号变化。显式拆出所有字段，以免扩充协议时遗漏比较。
    pub fn reused_revision(&self, previous: &Self) -> Option<u64> {
        (self.same_header(previous) && self.nodes == previous.nodes).then_some(self.revision)
    }

    fn same_header(&self, previous: &Self) -> bool {
        let Self {
            revision: _,
            viewport,
            dpr,
            url,
            base,
            roots,
            scheme,
            focused,
            field,
            nodes: _,
        } = self;
        *viewport == previous.viewport
            && *dpr == previous.dpr
            && *roots == previous.roots
            && *scheme == previous.scheme
            && *focused == previous.focused
            && url == &previous.url
            && base == &previous.base
            && field == &previous.field
    }

    /// 按实际预留容量限制发送端常驻的比较基线，不把大输入框或密集列表留到下一帧。
    pub fn fits_cache(&self, budget: usize) -> bool {
        let mut bytes = size_of::<Self>()
            + self.nodes.capacity() * size_of::<HostNode>()
            + self.url.capacity()
            + self.base.as_ref().map_or(0, String::capacity)
            + self.field.as_ref().map_or(0, |f| f.text.capacity());
        for node in &self.nodes {
            if bytes > budget {
                return false;
            }
            bytes += match &node.kind {
                Kind::Document => 0,
                Kind::Text(text) => text.capacity(),
                Kind::Element { tag, attrs } => {
                    tag.capacity()
                        + attrs.capacity() * size_of::<(u8, String)>()
                        + attrs
                            .iter()
                            .map(|(_, value)| value.capacity())
                            .sum::<usize>()
                }
            };
        }
        bytes <= budget
    }

    /// 按焦点、可见命中节点的顺序收集，每条父链只传一次。超出预算时仍由页面本身命中。
    pub fn capture(snapshot: &Snapshot, visible: impl IntoIterator<Item = NodeId>) -> Self {
        Self::capture_changed(snapshot, visible, None).expect("initial host projection")
    }

    /// 始终按当前快照重走命中链。只要前缀相同就借用旧投影，避免每次动画
    /// 都为相同的标签、文本和白名单属性分配字符串。None 仅表示版本号可单发。
    pub fn capture_changed(
        snapshot: &Snapshot,
        visible: impl IntoIterator<Item = NodeId>,
        previous: Option<&Self>,
    ) -> Option<Self> {
        let dom = &snapshot.dom;
        let root = HostNode {
            id: dom.document,
            parent: None,
            kind: Kind::Document,
            no_select: false,
            no_pointer: false,
        };
        let old = previous.map_or(&[][..], |p| p.nodes.as_slice());
        let mut nodes = if old.first() == Some(&root) {
            Vec::new()
        } else {
            vec![root]
        };
        let mut depths = HashMap::with_capacity(old.len().min(MAX_NODES));
        depths.insert(dom.document, 0usize);
        let mut remaining = MAX_CONTENT;
        let mut path = Vec::new();
        let roots = [dom.html, dom.head, dom.body];
        for id in roots.into_iter().chain(dom.focused).chain(visible) {
            if depths.len() >= MAX_NODES {
                break;
            }
            let Some(depth) = Self::capture_path(snapshot, id, &depths, &mut path) else {
                continue;
            };
            for (level, &(id, parent)) in path.iter().rev().enumerate() {
                let Some(node) = dom.get(id) else { break };
                if node.is_text()
                    && matches!(
                        dom.get(parent).and_then(Node::tag),
                        Some("script" | "style" | "textarea")
                    )
                {
                    break;
                }
                let no_select = snapshot.style(id, "user-select") == Some("none");
                let no_pointer = snapshot.style(id, "pointer-events") == Some("none");
                let same = nodes.is_empty()
                    && old.get(depths.len()).is_some_and(|prior| {
                        prior.id == id
                            && prior.parent == Some(parent)
                            && prior.no_select == no_select
                            && prior.no_pointer == no_pointer
                            && prior.kind.matches_node(node, &mut remaining)
                    });
                if !same {
                    let Some(kind) = Kind::capture(node, &mut remaining) else {
                        break;
                    };
                    if nodes.is_empty() {
                        nodes.extend_from_slice(&old[..depths.len()]);
                    }
                    nodes.push(HostNode {
                        id,
                        parent: Some(parent),
                        kind,
                        no_select,
                        no_pointer,
                    });
                }
                depths.insert(id, depth + level + 1);
            }
        }
        let mut current = Self::capture_header(snapshot, &depths, nodes);
        if current.nodes.is_empty() {
            if old.len() == depths.len() && previous.is_some_and(|p| current.same_header(p)) {
                return None;
            }
            current.nodes.extend_from_slice(&old[..depths.len()]);
        }
        Some(current)
    }

    fn capture_path(
        snapshot: &Snapshot,
        id: NodeId,
        depths: &HashMap<NodeId, usize>,
        path: &mut Vec<(NodeId, NodeId)>,
    ) -> Option<usize> {
        let dom = &snapshot.dom;
        let mut at = snapshot.pseudo_source(id).map_or(id, |(source, _)| source);
        path.clear();
        // 父节点先于子节点。只走真实的平面树，跳过已移除、不可见的孤立子树。
        while !depths.contains_key(&at) && path.len() < MAX_DEPTH {
            let Some(parent) = dom.flat_parent(at) else {
                break;
            };
            path.push((at, parent));
            at = parent;
        }
        let depth = *depths.get(&at)?;
        if depth + path.len() > MAX_DEPTH || depths.len() + path.len() > MAX_NODES {
            return None;
        }
        Some(depth)
    }

    fn capture_header(
        snapshot: &Snapshot,
        depths: &HashMap<NodeId, usize>,
        nodes: Vec<HostNode>,
    ) -> Self {
        let dom = &snapshot.dom;
        let roots = [dom.html, dom.head, dom.body];
        let focused = dom
            .focused
            .filter(|id| depths.contains_key(id) && dom.get(*id).is_some_and(Node::is_element));
        Self {
            revision: snapshot.revision,
            viewport: snapshot.viewport,
            dpr: snapshot.device_pixel_ratio,
            url: address(&snapshot.url),
            base: (snapshot.url != snapshot.base_url).then(|| address(&snapshot.base_url)),
            roots: roots.map(|id| {
                if depths.contains_key(&id) {
                    id
                } else {
                    dom.document
                }
            }),
            scheme: Scheme::capture(snapshot),
            focused,
            field: focused.and_then(|id| Field::capture(dom.get(id)?)),
            nodes,
        }
    }

    // 输入编号可能稀疏、跨代或伪造。只允许指向已验证的父节点，整个过程无需递归。
    fn tree(nodes: Vec<HostNode>, (html, scheme): (NodeId, Scheme)) -> io::Result<(Dom, Computed)> {
        if nodes.is_empty() || nodes.len() > MAX_NODES {
            return Err(invalid());
        }
        let mut dom = Dom::empty_arena();
        dom.document = nodes[0].id;
        let mut depths = HashMap::with_capacity(nodes.len());
        let mut remaining = MAX_CONTENT;
        let mut overrides = HashMap::new();
        for item in nodes {
            let id = item.id;
            let (index, generation) = split(id);
            if generation > MAX_GENERATION || dom.id_at(index).is_some() {
                return Err(invalid());
            }
            let mut node = item.kind.decode(&mut remaining)?;
            let depth = match item.parent {
                None if dom.live == 0 && matches!(node.kind, NodeKind::Document) => 0,
                Some(parent) if !matches!(node.kind, NodeKind::Document) => {
                    let depth = depths.get(&parent).copied().ok_or_else(invalid)? + 1usize;
                    let up = dom.node_mut(parent).ok_or_else(invalid)?;
                    if depth > MAX_DEPTH || up.is_text() {
                        return Err(invalid());
                    }
                    up.children_mut().push(id);
                    node.set_parent(Some(parent));
                    depth
                }
                _ => return Err(invalid()),
            };
            depths.insert(id, depth);
            dom.named_values.add_node(&node);
            dom.id_index.add_node(id, &node);
            *dom.slots.host_slot(index) = Slot {
                generation,
                connected: true,
                node: Some(Arc::new(node)),
            };
            dom.live += 1;
            if item.no_select || item.no_pointer {
                let mut style = Style::default();
                if item.no_select {
                    style.insert("user-select".into(), "none".into());
                }
                if item.no_pointer {
                    style.insert("pointer-events".into(), "none".into());
                }
                overrides.insert(id, style);
            }
        }
        if let Some(scheme) = scheme.style() {
            overrides
                .entry(html)
                .or_default()
                .insert("color-scheme".into(), scheme.into());
        }
        let mut styles = Computed::default();
        styles.apply_overrides(&overrides);
        Ok((dom, styles))
    }

    /// 校验渲染进程传入的视口、交互树与输入法状态，重建宿主可读的快照。
    pub fn into_snapshot(self) -> io::Result<Snapshot> {
        if ![self.viewport.0, self.viewport.1]
            .into_iter()
            .all(|n| n > 0. && n <= 16384.)
            || !(self.dpr > 0. && self.dpr <= 32.)
            || self.url.len() > MAX_URL
            || self.base.as_ref().is_some_and(|base| base.len() > MAX_URL)
        {
            return Err(invalid());
        }
        let (mut dom, styles) = Self::tree(self.nodes, (self.roots[0], self.scheme))?;
        if self
            .roots
            .into_iter()
            .any(|id| id != dom.document && !dom.get(id).is_some_and(Node::is_element))
            || self
                .focused
                .is_some_and(|id| !dom.get(id).is_some_and(Node::is_element))
        {
            return Err(invalid());
        }
        [dom.html, dom.head, dom.body] = self.roots;
        dom.focused = self.focused;
        dom.revision = self.revision;
        dom.pinned.extend(self.roots);
        dom.pinned.insert(dom.document);
        if let Some(field) = self.field {
            let focus = dom
                .node_mut(self.focused.ok_or_else(invalid)?)
                .ok_or_else(invalid)?;
            if !Field::accepts(focus) {
                return Err(invalid());
            }
            focus.set_draft(Some(field.decode()?));
        }
        let base_url = self.base.unwrap_or_else(|| self.url.clone());
        Ok(Self::assemble(
            dom,
            styles,
            self.viewport,
            self.dpr,
            self.url,
            base_url,
        ))
    }

    /// 仅对已校验的宿主投影换版本。保留 UI 正在读取的旧快照，共享节点与样式。
    pub fn revised(previous: &Snapshot, revision: u64) -> Snapshot {
        if previous.revision == revision {
            return previous.clone();
        }
        let mut dom = previous.dom.clone();
        dom.revision = revision;
        Self::assemble(
            dom,
            previous.styles.clone(),
            previous.viewport,
            previous.device_pixel_ratio,
            previous.url.clone(),
            previous.base_url.clone(),
        )
    }

    /// 同一份投影换一个视口尺寸和像素比，用于把缩放后的页面放回窗口坐标。
    pub fn resized(view: &Snapshot, viewport: (f32, f32), device_pixel_ratio: f32) -> Snapshot {
        Self::assemble(
            view.dom.clone(),
            view.styles.clone(),
            viewport,
            device_pixel_ratio,
            view.url.clone(),
            view.base_url.clone(),
        )
    }

    fn assemble(
        dom: Dom,
        styles: Computed,
        viewport: (f32, f32),
        device_pixel_ratio: f32,
        url: String,
        base_url: String,
    ) -> Snapshot {
        Snapshot(Arc::new(SnapshotData {
            revision: dom.revision,
            dom,
            styles,
            viewport,
            device_pixel_ratio,
            base_url,
            url,
            scroll_offsets: Default::default(),
            media: Default::default(),
            canvases: Default::default(),
            images: Default::default(),
            image_sources: Default::default(),
            pseudo: Default::default(),
            scroll_animations: Default::default(),
        }))
    }
}

impl Kind {
    fn attributes<'a>(
        node: &'a Node,
        remaining: &'a mut usize,
    ) -> impl Iterator<Item = (u8, &'a str)> {
        ATTRS.iter().enumerate().filter_map(move |(index, name)| {
            let value = node.attr(name)?;
            if value.len() > MAX_URL || value.len() > *remaining {
                return None;
            }
            *remaining -= value.len();
            Some((index as u8, value))
        })
    }

    fn matches_node(&self, node: &Node, remaining: &mut usize) -> bool {
        // 不匹配时仍要用原有的字节额度收集真实节点。
        let mut budget = *remaining;
        let same = match (self, &node.kind) {
            (Self::Element { tag, attrs }, NodeKind::Element(name)) => {
                let actual = if name.len() <= MAX_TAG {
                    name.as_ref()
                } else {
                    "span"
                };
                tag == actual
                    && Self::attributes(node, &mut budget)
                        .eq(attrs.iter().map(|(k, v)| (*k, v.as_str())))
            }
            (Self::Text(old), NodeKind::Text(text)) => {
                let len = text.floor_char_boundary(budget.min(1024));
                budget -= len;
                old == &text[..len]
            }
            _ => false,
        };
        if same {
            *remaining = budget;
        }
        same
    }

    fn capture(node: &Node, remaining: &mut usize) -> Option<Self> {
        match &node.kind {
            NodeKind::Element(tag) => {
                let attrs = Self::attributes(node, remaining)
                    .map(|(index, value)| (index, value.to_owned()))
                    .collect();
                let tag = if tag.len() <= MAX_TAG {
                    tag.as_ref()
                } else {
                    "span"
                };
                Some(Self::Element {
                    tag: tag.to_owned(),
                    attrs,
                })
            }
            NodeKind::Text(text) => {
                let len = text.floor_char_boundary((*remaining).min(1024));
                *remaining -= len;
                Some(Self::Text(text[..len].to_owned()))
            }
            _ => None,
        }
    }

    fn decode(self, remaining: &mut usize) -> io::Result<Node> {
        match self {
            Self::Document => Ok(Node::new(NodeKind::Document)),
            Self::Text(text) => {
                *remaining = remaining.checked_sub(text.len()).ok_or_else(invalid)?;
                Ok(Node::new(NodeKind::Text(text.into())))
            }
            Self::Element { tag, attrs } => {
                if tag.len() > MAX_TAG {
                    return Err(invalid());
                }
                let mut node = Node::new(NodeKind::Element(atoms::intern_tag(&tag)));
                let mut values = Vec::with_capacity(attrs.len());
                let mut prev = None;
                for (index, value) in attrs {
                    let name = ATTRS.get(index as usize).ok_or_else(invalid)?;
                    if prev.is_some_and(|old| old >= index) || value.len() > MAX_URL {
                        return Err(invalid());
                    }
                    *remaining = remaining.checked_sub(value.len()).ok_or_else(invalid)?;
                    values.push((atoms::intern_attr(name), value.into_boxed_str()));
                    prev = Some(index);
                }
                if !values.is_empty() {
                    node.element_mut().attrs = values.into_boxed_slice();
                }
                Ok(node)
            }
        }
    }
}

impl Field {
    // 只传正处于输入状态的文本框。密码、文件路径与其他表单的值不进入帧。
    fn accepts(node: &Node) -> bool {
        node.tag() == Some("textarea")
            || (node.tag() == Some("input")
                && matches!(
                    node.attr("type")
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .as_str(),
                    "" | "text" | "search" | "url" | "tel" | "email" | "number"
                ))
    }

    fn capture(node: &Node) -> Option<Self> {
        let draft = node.draft()?;
        (Self::accepts(node) && draft.text().len() <= MAX_FIELD).then(|| Self {
            text: draft.text().to_owned(),
            selection: draft.selection(),
            reversed: draft.is_reversed(),
            marked: draft.marked(),
        })
    }

    fn decode(self) -> io::Result<Draft> {
        if self.text.len() > MAX_FIELD || self.text.get(self.selection.clone()).is_none() {
            return Err(invalid());
        }
        let mut draft = Draft::new(self.text);
        if let Some(range) = self.marked {
            if range.is_empty()
                || self.selection.start < range.start
                || self.selection.end > range.end
            {
                return Err(invalid());
            }
            let marked = draft
                .text()
                .get(range.clone())
                .ok_or_else(invalid)?
                .to_owned();
            let selected = utf8_offset_to_utf16(&marked, self.selection.start - range.start)
                ..utf8_offset_to_utf16(&marked, self.selection.end - range.start);
            draft.replace_and_mark_utf16(
                Some(draft.range_to_utf16(range)),
                &marked,
                Some(selected),
            );
        } else {
            draft.select_range(self.selection, self.reversed);
        }
        Ok(draft)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::{INDEX_MASK, join};

    fn snapshot(dom: Dom) -> Snapshot {
        Snapshot(Arc::new(SnapshotData {
            dom,
            styles: Computed::default(),
            revision: 89,
            viewport: (940., 630.),
            device_pixel_ratio: 1.25,
            base_url: "https://example.test/base/".into(),
            url: "https://example.test/".into(),
            scroll_offsets: Default::default(),
            media: Default::default(),
            canvases: Default::default(),
            images: Default::default(),
            image_sources: Default::default(),
            pseudo: Default::default(),
            scroll_animations: Default::default(),
        }))
    }

    fn project(dom: Dom, hits: &[NodeId]) -> io::Result<Snapshot> {
        let frame = HostSnapshot::capture(&snapshot(dom), hits.iter().copied());
        let bytes = serde_json::to_vec(&frame)?;
        serde_json::from_slice::<HostSnapshot>(&bytes)?.into_snapshot()
    }

    #[test]
    fn keeps_ancestors_and_active_composition_but_omits_private_page_data() -> io::Result<()> {
        let mut dom = Dom::new();
        let link = dom.create_element("a");
        dom.set_attr(link, "href", "open");
        dom.set_attr(link, "onclick", "run()");
        dom.set_attr(link, "data-private", "private");
        dom.set_attr(link, "id", "visible");
        dom.append(dom.body, link);
        let text = dom.create_text("查看");
        dom.append(link, text);
        let button = dom.create_element("button");
        dom.append(dom.body, button);
        let input = dom.create_element("input");
        dom.set_attr(input, "value", "old");
        dom.append(dom.body, input);
        dom.focused = Some(input);
        let mut draft = Draft::new("🙂");
        draft.replace_and_mark_utf16(None, "ni好", Some(1..2));
        dom.get_mut(input)
            .expect("input")
            .set_draft(Some(draft.clone()));

        let view = project(dom, &[text, link, text])?;
        assert_eq!(view.viewport, (940., 630.));
        assert_eq!(view.device_pixel_ratio, 1.25);
        assert_eq!(view.revision, 89);
        assert_eq!(view.base_url, "https://example.test/base/");
        assert_eq!(view.dom.focused, Some(input));
        assert_eq!(
            view.dom.element_by_id(view.dom.document, "visible"),
            Some(link)
        );
        assert_eq!(view.dom.children(link), &[text]);
        assert_eq!(view.dom.parent(text), Some(link));
        assert_eq!(view.dom.text_content(link), "查看");
        assert!(view.dom.is_connected(input));
        assert!(!view.dom.exists(button));
        let field = view.dom.get(input).expect("field");
        assert_eq!(field.draft(), Some(&draft));
        assert_eq!(field.attr("value"), None);
        let node = view.dom.get(link).expect("link");
        assert_eq!(node.attr("href"), Some("open"));
        assert_eq!(node.attr("onclick"), None);
        assert_eq!(node.attr("data-private"), None);
        Ok(())
    }

    #[test]
    fn selected_text_keeps_direction_and_non_text_controls_do_not_send_values() -> io::Result<()> {
        let mut dom = Dom::new();
        let input = dom.create_element("input");
        dom.append(dom.body, input);
        dom.focused = Some(input);
        let mut draft = Draft::new("🙂汉字");
        draft.select_range(4..7, true);
        dom.get_mut(input)
            .expect("field")
            .set_draft(Some(draft.clone()));
        let view = project(dom.clone(), &[])?;
        assert_eq!(view.dom.get(input).and_then(Node::draft), Some(&draft));

        dom.set_attr(input, "type", "file");
        dom.get_mut(input).expect("field").set_draft(Some(draft));
        let projected = HostSnapshot::capture(&snapshot(dom), [input]);
        assert!(projected.field.is_none());
        assert!(!serde_json::to_string(&projected)?.contains("汉字"));
        Ok(())
    }

    fn element(id: NodeId, parent: NodeId) -> HostNode {
        HostNode {
            id,
            parent: Some(parent),
            kind: Kind::Element {
                tag: "input".into(),
                attrs: Vec::new(),
            },
            no_select: true,
            no_pointer: false,
        }
    }

    fn small() -> HostSnapshot {
        HostSnapshot::capture(&snapshot(Dom::new()), [])
    }

    #[test]
    fn the_root_color_scheme_reaches_the_host() {
        let dom = Dom::new();
        let html = dom.html;
        for (declared, received) in [
            ("normal", None),
            ("only light", None),
            ("dark", Some("dark")),
            ("light dark", Some("light dark")),
        ] {
            let mut style = Style::default();
            style.insert("color-scheme".into(), declared.into());
            let source = snapshot(dom.clone()).with_style_overrides(&[(html, style)].into());
            let sent = HostSnapshot::capture(&source, []);
            let shown = sent.into_snapshot().expect("host projection");
            assert_eq!(shown.style(html, "color-scheme"), received, "{declared}");
        }
    }

    #[test]
    fn borrowed_projection_preserves_hit_order_fields_and_late_changes() {
        let mut dom = Dom::new();
        let a = dom.create_element("a");
        dom.set_attr(a, "href", "/one");
        dom.append(dom.body, a);
        let text = dom.create_text("位置");
        dom.append(a, text);
        let input = dom.create_element("input");
        dom.append(dom.body, input);
        let hits = [text, a, input];
        let old = HostSnapshot::capture(&snapshot(dom.clone()), hits);
        let check = |source: &Dom, visible: &[NodeId], equal: bool| {
            let view = snapshot(source.clone());
            let full = HostSnapshot::capture(&view, visible.iter().copied());
            let delta = HostSnapshot::capture_changed(&view, visible.iter().copied(), Some(&old));
            assert_eq!(delta.is_none(), equal);
            assert_eq!(
                full.reused_revision(delta.as_ref().unwrap_or(&old)),
                Some(view.revision)
            );
        };
        check(&dom, &hits, true);
        check(&dom, &[input, a, text], false);
        check(&dom, &[text], false);
        dom.set_attr(a, "data-private", "ignored");
        check(&dom, &hits, true);
        dom.set_attr(input, "aria-label", "changed");
        check(&dom, &hits, false);
        dom.set_attr(a, "href", "/two");
        check(&dom, &hits, false);
        dom.focused = Some(input);
        dom.get_mut(input)
            .unwrap()
            .set_draft(Some(Draft::new("未保存")));
        check(&dom, &hits, false);
    }

    #[test]
    fn projection_compares_interaction_state_even_at_the_same_revision() -> io::Result<()> {
        let mut dom = Dom::new();
        let input = dom.create_element("input");
        dom.append(dom.body, input);
        dom.focused = Some(input);
        let mut draft = Draft::new("编写");
        draft.select_range(0..3, false);
        dom.get_mut(input).unwrap().set_draft(Some(draft));
        let original = HostSnapshot::capture(&snapshot(dom), [input]);
        let mut changed = original.clone();
        changed.revision += 1;
        assert_eq!(changed.reused_revision(&original), Some(changed.revision));
        let old = original.clone().into_snapshot()?;
        let same = HostSnapshot::revised(&old, old.revision);
        assert!(Arc::ptr_eq(&old.0, &same.0));
        let new = HostSnapshot::revised(&old, changed.revision);
        assert_eq!(new.revision, new.dom.revision);
        assert_eq!(new.dom.focused, Some(input));
        assert!(std::ptr::eq(
            old.dom.get(input).unwrap(),
            new.dom.get(input).unwrap()
        ));
        assert_eq!(new.base_url, old.base_url);

        let differs = |edit: fn(&mut HostSnapshot)| {
            let mut next = original.clone();
            edit(&mut next);
            assert_eq!(next.reused_revision(&original), None);
        };
        differs(|p| p.viewport.0 += 1.);
        differs(|p| p.dpr += 1.);
        differs(|p| p.base = None);
        differs(|p| p.focused = None);
        differs(|p| p.field.as_mut().unwrap().selection = 0..0);
        differs(|p| p.field.as_mut().unwrap().reversed = true);
        differs(|p| p.field.as_mut().unwrap().marked = Some(0..3));
        differs(|p| p.field.as_mut().unwrap().text.push('字'));
        differs(|p| p.nodes.last_mut().unwrap().no_pointer = true);
        differs(|p| p.nodes.last_mut().unwrap().no_select = true);
        differs(|p| p.nodes.last_mut().unwrap().parent = None);
        differs(|p| {
            let Kind::Element { attrs, .. } = &mut p.nodes.last_mut().unwrap().kind else {
                panic!("expected input")
            };
            attrs.push((1, String::new()));
        });
        Ok(())
    }

    #[test]
    fn sparse_slots_preserve_generations_and_reject_aliases() -> io::Result<()> {
        let mut frame = small();
        let node = join(INDEX_MASK as usize, MAX_GENERATION);
        let body = frame.roots[2];
        frame.nodes.push(element(node, body));
        let view = frame.into_snapshot()?;
        assert!(view.dom.is_connected(node));
        assert_eq!(view.dom.parent(node), Some(body));
        assert!(!view.dom.exists(INDEX_MASK));
        assert_eq!(view.dom.len(), 5);
        assert_eq!(view.style(node, "user-select"), Some("none"));

        for bad in [node, INDEX_MASK, u32::MAX] {
            let mut frame = small();
            frame.nodes.push(element(node, body));
            frame.nodes.push(element(bad, body));
            assert!(frame.into_snapshot().is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_cycles_forward_edges_and_overdeep_chains() {
        let mut cycle = small();
        cycle.nodes.push(element(4, 5));
        cycle.nodes.push(element(5, 4));
        assert!(cycle.into_snapshot().is_err());
        let mut self_edge = small();
        self_edge.nodes.push(element(4, 4));
        assert!(self_edge.into_snapshot().is_err());
        let mut deep = small();
        for i in 4..(MAX_DEPTH as u32 + 8) {
            deep.nodes.push(element(i, i - 1));
        }
        assert!(deep.into_snapshot().is_err());
    }

    #[test]
    fn rejects_forged_focus_bad_dimensions_and_invalid_utf8_offsets() {
        let mut bad = small();
        bad.focused = Some(40);
        assert!(bad.into_snapshot().is_err());
        for value in [0., f32::NAN, -1., f32::INFINITY, 16385.] {
            let mut bad = small();
            bad.viewport.0 = value;
            assert!(bad.into_snapshot().is_err());
        }
        let mut bad = small();
        bad.focused = Some(4);
        bad.nodes.push(element(4, 3));
        bad.field = Some(Field {
            text: "汉".into(),
            selection: 1..2,
            reversed: false,
            marked: None,
        });
        assert!(bad.into_snapshot().is_err());
    }

    #[test]
    fn capture_is_bounded_and_decoder_rejects_an_oversized_sequence() -> io::Result<()> {
        let mut dom = Dom::new();
        let ids: Vec<_> = (0..MAX_NODES)
            .map(|_| {
                let id = dom.create_element("p");
                dom.append(dom.body, id);
                id
            })
            .collect();
        let mut frame = HostSnapshot::capture(&snapshot(dom), ids);
        assert_eq!(frame.nodes.len(), MAX_NODES);
        frame.nodes.push(element(MAX_NODES as u32, 3));
        let bytes = serde_json::to_vec(&frame)?;
        assert!(serde_json::from_slice::<HostSnapshot>(&bytes).is_err());
        Ok(())
    }
}
