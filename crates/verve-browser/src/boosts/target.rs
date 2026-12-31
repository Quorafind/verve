//! 一次选取的结果。渲染进程回答从选中元素到外层容器的结构与当前取值，
//! 选择器和展示文字都由宿主生成，页面内容不能直接进入样式表。

use std::fmt::Write as _;

#[cfg(feature = "renderer-process")]
use serde::{Deserialize, Serialize};
use verve_dom::{Dom, NodeId};

use super::element::Property;
use super::{PickPath, pick_element, pick_path, simple_ident};

/// 面包屑最多展示的层数。
const DEPTH: usize = 6;
const CLASSES: usize = 4;

#[cfg_attr(feature = "renderer-process", derive(Serialize, Deserialize))]
pub(crate) struct Picked {
    #[cfg_attr(
        feature = "renderer-process",
        serde(deserialize_with = "verve_dom::bounded_vec::<_, _, DEPTH>")
    )]
    nodes: Vec<PickedNode>,
}

#[cfg_attr(feature = "renderer-process", derive(Serialize, Deserialize))]
struct PickedNode {
    path: PickPath,
    tag: String,
    id: Option<String>,
    class: Option<String>,
    peers: Option<(Peers, u32)>,
    values: [Option<u32>; Property::COUNT],
}

/// 标签和类名，写成 `article.card`。
#[derive(Clone)]
#[cfg_attr(feature = "renderer-process", derive(Serialize, Deserialize))]
struct Names {
    tag: String,
    #[cfg_attr(
        feature = "renderer-process",
        serde(deserialize_with = "verve_dom::bounded_vec::<_, _, CLASSES>")
    )]
    classes: Vec<String>,
}

impl Names {
    fn css(&self) -> Option<String> {
        if !simple_ident(&self.tag) {
            return None;
        }
        let mut css = self.tag.clone();
        for class in &self.classes {
            if !simple_ident(class) {
                return None;
            }
            let _ = write!(css, ".{class}");
        }
        Some(css)
    }
}

/// 与选中元素同类的一组元素。
#[cfg_attr(feature = "renderer-process", derive(Serialize, Deserialize))]
enum Peers {
    /// 标签和类名相同。
    Named(Names),
    /// 同一父元素下的同名标签。
    Siblings,
    /// 位于同类容器中的同名标签，例如每张卡片里的标题。
    Within(Names),
}

/// 面包屑中的一层，可以单独调整，也可以连同类元素一起调整。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub label: String,
    pub exact: String,
    pub similar: Option<(String, u32)>,
    /// 选取时页面上的取值，用作加减的起点。
    pub(super) values: [Option<u32>; Property::COUNT],
}

impl PickedNode {
    fn target(self) -> Option<Target> {
        let exact = self.path.css()?;
        let tag = Some(self.tag).filter(|tag| simple_ident(tag));
        let similar = self
            .peers
            .filter(|(_, count)| *count > 1)
            .zip(tag.as_deref())
            .and_then(|((peers, count), tag)| {
                let css = match peers {
                    Peers::Named(names) => names.css()?,
                    Peers::Siblings => format!("{} > {tag}", self.path.parent()?),
                    Peers::Within(names) => format!("{} {tag}", names.css()?),
                };
                Some((css, count))
            });
        let mut label = tag.unwrap_or_else(|| "element".into());
        if let Some(id) = self.id.filter(|id| simple_ident(id)) {
            let _ = write!(label, "#{id}");
        } else if let Some(class) = self.class.filter(|class| simple_ident(class)) {
            let _ = write!(label, ".{class}");
        }
        if label.len() > 28 {
            // 标识符只含 ASCII，可以按字节截断。
            label.truncate(27);
            label.push('…');
        }
        let mut values = self.values;
        for (property, value) in Property::ALL.into_iter().zip(&mut values) {
            *value = value.map(|value| property.clamp(value));
        }
        Some(Target {
            label,
            exact,
            similar,
            values,
        })
    }
}

impl Picked {
    /// 从选中的元素开始，直到第一个无法验证的外层容器。
    pub(super) fn targets(self) -> Vec<Target> {
        self.nodes
            .into_iter()
            .map_while(PickedNode::target)
            .take(DEPTH)
            .collect()
    }
}

fn names(dom: &Dom, node: NodeId) -> Option<Names> {
    let item = dom.get(node)?;
    Some(Names {
        tag: item.tag().filter(|tag| simple_ident(tag))?.to_owned(),
        classes: item
            .attr("class")
            .unwrap_or_default()
            .split_ascii_whitespace()
            .filter(|class| simple_ident(class))
            .take(CLASSES)
            .map(str::to_owned)
            .collect(),
    })
}

fn count(dom: &Dom, css: &str) -> Option<u32> {
    let count = dom.query_all(dom.document, css).len();
    (count > 1).then_some(count as u32)
}

/// 全部类名最能代表同类元素。`active` 之类的状态会让它落单，此时改用匹配最少的单个类名。
fn named(dom: &Dom, node: NodeId) -> Option<(Names, u32)> {
    let names = names(dom, node).filter(|names| !names.classes.is_empty())?;
    if let Some(count) = count(dom, &names.css()?) {
        return Some((names, count));
    }
    names
        .classes
        .into_iter()
        .filter_map(|class| {
            let single = Names {
                tag: names.tag.clone(),
                classes: vec![class],
            };
            let count = count(dom, &single.css()?)?;
            Some((single, count))
        })
        .min_by_key(|(_, count)| *count)
}

/// 没有可用类名时依次尝试同一父元素下的同名标签，以及同类容器中的同名标签。
fn peers(dom: &Dom, node: NodeId, tag: &str) -> Option<(Peers, u32)> {
    if let Some((names, count)) = named(dom, node) {
        return Some((Peers::Named(names), count));
    }
    let parent = dom.parent(node)?;
    let siblings = dom
        .children(parent)
        .iter()
        .filter(|id| dom.get(**id).and_then(|item| item.tag()) == Some(tag))
        .count();
    if siblings > 1 {
        return Some((Peers::Siblings, siblings as u32));
    }
    std::iter::successors(Some(parent), |node| dom.parent(*node))
        .take_while(|node| *node != dom.body)
        .take(DEPTH)
        .find_map(|ancestor| {
            let (names, _) = named(dom, ancestor)?;
            let count = count(dom, &format!("{} {tag}", names.css()?))?;
            Some((Peers::Within(names), count))
        })
}

/// 必须在原始文档中计算，宿主的投影会省略不可见的兄弟和类名。
pub(crate) fn picked<'a>(
    dom: &Dom,
    node: NodeId,
    style: impl Fn(NodeId, &str) -> Option<&'a str>,
) -> Option<Picked> {
    let mut node = pick_element(dom, node)?;
    let mut nodes = Vec::new();
    while node != dom.body && nodes.len() < DEPTH {
        let Some((path, _)) = pick_path(dom, node) else {
            break;
        };
        let item = dom.get(node)?;
        let tag = item.tag()?;
        nodes.push(PickedNode {
            path,
            tag: tag.to_owned(),
            id: item
                .attr("id")
                .filter(|id| simple_ident(id))
                .map(str::to_owned),
            class: names(dom, node).and_then(|names| names.classes.into_iter().next()),
            peers: simple_ident(tag).then(|| peers(dom, node, tag)).flatten(),
            values: Property::ALL.map(|property| property.read(|name| style(node, name))),
        });
        node = dom.parent(node)?;
    }
    (!nodes.is_empty()).then_some(Picked { nodes })
}

/// 悬停时显示在高亮框旁的说明。页面文字进入浏览器界面前只保留标识符。
pub fn describe(dom: &Dom, node: NodeId, (width, height): (f32, f32)) -> String {
    let mut text = String::from("element");
    if let Some(item) = dom.get(node) {
        if let Some(tag) = item.tag().filter(|tag| simple_ident(tag)) {
            tag.clone_into(&mut text);
        }
        if let Some(id) = item.attr("id").filter(|id| simple_ident(id)) {
            let _ = write!(text, "#{id}");
        } else if let Some(class) = item.attr("class").and_then(|names| {
            names
                .split_ascii_whitespace()
                .find(|name| simple_ident(name))
        }) {
            let _ = write!(text, ".{class}");
        }
    }
    if text.len() > 40 {
        text.truncate(39);
        text.push('…');
    }
    let _ = write!(text, "  {width:.0} × {height:.0}");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> (Dom, [NodeId; 3]) {
        let mut dom = Dom::new();
        let list = dom.create_element("ul");
        dom.set_attr(list, "id", "menu");
        dom.append(dom.body, list);
        let items = ["item active", "item", "item{}body"].map(|class| {
            let item = dom.create_element("li");
            dom.set_attr(item, "class", class);
            dom.append(list, item);
            item
        });
        (dom, items)
    }

    #[test]
    fn a_pick_offers_its_ancestors_and_similar_elements() {
        let (mut dom, [first, second, odd]) = page();
        let text = dom.create_text("Home");
        dom.append(first, text);
        let style = |_: NodeId, name: &str| match name {
            "color" => Some("rgb(255, 0, 16)"),
            "background-color" => Some("rgba(0, 0, 0, 0)"),
            "font-size" => Some("17.6px"),
            "opacity" => Some("0.5"),
            "max-width" => Some("none"),
            _ => None,
        };
        let targets = picked(&dom, text, style).expect("element").targets();
        assert_eq!(targets.len(), 2);
        // `active` 只出现一次，同类元素由 `item` 决定。
        assert_eq!(targets[0].similar, Some(("li.item".into(), 2)));
        assert_eq!(targets[0].label, "li.item");
        assert_eq!(targets[1].label, "ul#menu");
        assert_eq!(targets[1].exact, "#menu");
        assert_eq!(targets[1].similar, None);
        let value = |property: Property| targets[0].values[property as usize];
        assert_eq!(value(Property::Color), Some(0xff0010));
        assert_eq!(value(Property::Background), None);
        assert_eq!(value(Property::Size), Some(18));
        assert_eq!(value(Property::Opacity), Some(50));
        assert_eq!(value(Property::Width), None);
        assert_eq!(dom.query_all(dom.document, &targets[0].exact), [first]);

        // 无法安全写出的类名不参与匹配，改用同一父元素下的同名标签。
        let targets = picked(&dom, odd, |_, _| None).expect("element").targets();
        let (css, count) = targets[0].similar.clone().expect("siblings");
        assert_eq!((css.as_str(), count), ("#menu > li", 3));
        assert_eq!(dom.query_all(dom.document, &css), [first, second, odd]);
        // 自身没有类名、也没有同名兄弟时，按所在的同类容器归类。
        for item in [first, second] {
            let link = dom.create_element("a");
            dom.append(item, link);
        }
        let link = dom.children(second)[0];
        let targets = picked(&dom, link, |_, _| None).expect("link").targets();
        assert_eq!(targets[0].similar, Some(("li.item a".into(), 2)));
        assert_eq!(describe(&dom, odd, (120.4, 32.)), "li  120 × 32");
        assert_eq!(describe(&dom, first, (9., 9.)), "li.item  9 × 9");
    }

    #[test]
    fn a_forged_answer_never_becomes_a_selector() {
        let node = |tag: &str, class: &str| PickedNode {
            path: PickPath {
                anchor: Some("menu".into()),
                steps: vec![(Some("li".into()), 1)],
            },
            tag: tag.into(),
            id: Some("x{}body".into()),
            class: Some(class.into()),
            peers: Some((
                Peers::Named(Names {
                    tag: tag.into(),
                    classes: vec![class.into()],
                }),
                4,
            )),
            values: [Some(u32::MAX); Property::COUNT],
        };
        for (tag, class) in [("li", "a{}body"), ("li, body", "item")] {
            let target = node(tag, class).target().expect("valid path");
            assert_eq!(target.similar, None);
            assert!(!target.label.contains(['{', ',']));
            assert_eq!(target.values[Property::Size as usize], Some(200));
        }
        let mut bad = node("li", "item");
        bad.path.steps[0].0 = Some("li{}".into());
        let picked = Picked {
            nodes: vec![bad, node("li", "item")],
        };
        assert!(picked.targets().is_empty());
    }
}
